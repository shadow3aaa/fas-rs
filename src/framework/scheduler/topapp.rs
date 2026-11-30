// Copyright 2024-2026, shadow3aaa, fas-rs contributors
//
// This file is part of fas-rs.
//
// fas-rs is free software: you can redistribute it and/or modify it under
// the terms of the GNU General Public License as published by the Free
// Software Foundation, either version 3 of the License, or (at your option)
// any later version.
//
// fas-rs is distributed in the hope that it will be useful, but WITHOUT ANY
// WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
// FOR A PARTICULAR PURPOSE. See the GNU General Public License for more
// details.
//
// You should have received a copy of the GNU General Public License along
// with fas-rs. If not, see <https://www.gnu.org/licenses/>.

use std::{
    fs,
    process::Command,
    time::{Duration, Instant},
};

use dumpsys_rs::Dumpsys;
use log::{error, warn};

const REFRESH_TIME: Duration = Duration::from_secs(1);

#[derive(Default)]
struct WindowsInfo {
    pub visible_freeform_window: bool,
    pub pids: Vec<i32>,
}

impl WindowsInfo {
    pub fn new(dump: &str) -> Self {
        let pids = Self::parse_top_app(dump);
        let visible_freeform_window = Self::detect_freeform_or_desktop_window(dump);

        Self {
            visible_freeform_window,
            pids,
        }
    }

    fn detect_freeform_or_desktop_window(dump: &str) -> bool {
        // Legacy & OEM freeform indicators (Android 12-16) plus Android 17
        // Desktop Windowing / Freeform / Bubble windowing mode indicators.
        dump.contains("freeform")
            || dump.contains("WINDOWING_MODE_FREEFORM")
            || dump.contains("FlexibleTaskCaptionView")
            || dump.contains("FlexibleTaskIndicatorView")
            || dump.contains("DesktopModeWindowDecor")
            || dump.contains("CaptionWindowDecoration")
            || dump
                .lines()
                .any(|line| {
                    let trimmed = line.trim();
                    trimmed.contains("mFreeformState=") && !trimmed.contains("mFreeformState=0")
                })
    }

    fn parse_top_app(dump: &str) -> Vec<i32> {
        // Some devices (e.g. phones with a back/secondary screen, foldables,
        // Android 17 multi-display / desktop setups) report more than one
        // `mFocusedApp` line in the window dump. Collect every one and resolve
        // a PID for each.
        let mut packages: Vec<&str> = dump
            .lines()
            .filter(|line| line.trim().starts_with("mFocusedApp="))
            .filter_map(Self::extract_package_name)
            .collect();

        // Android 17 fallback: if `mFocusedApp=` is absent or null during
        // desktop/freeform focus transitions, fall back to `mCurrentFocus=`.
        if packages.is_empty() {
            packages = dump
                .lines()
                .filter(|line| line.trim().starts_with("mCurrentFocus="))
                .filter_map(Self::extract_package_name)
                .collect();
        }

        if packages.is_empty() {
            return Vec::new();
        }

        let mut pids = Vec::new();
        for pkg in packages {
            let Some(pid) = Self::parse_a17_format(dump, pkg)
                .or_else(|| Self::parse_a16_format(dump, pkg))
                .or_else(|| Self::parse_a15_format(dump, pkg))
                .or_else(|| Self::resolve_pid_from_proc(pkg))
            else {
                continue;
            };
            if !pids.contains(&pid) {
                pids.push(pid);
            }
        }
        pids
    }

    fn extract_package_name(line: &str) -> Option<&str> {
        line.split_whitespace()
            .find(|p| p.contains('/'))?
            .split('/')
            .next()
            .map(|pkg| pkg.trim_matches(|c: char| c == '{' || c == '}'))
            .filter(|pkg| !pkg.is_empty())
    }

    fn window_header_matches_package(line: &str, package_name: &str) -> bool {
        if !line.contains("Window #") {
            return false;
        }
        // Skip system-owned splash/starting windows whose mSession belongs to system_server.
        if line.contains("Splash Screen ") || line.contains("Starting ") {
            return false;
        }
        line.split_whitespace().any(|token| {
            let clean = token.trim_matches(|c: char| c == '{' || c == '}' || c == ':');
            clean == package_name
                || clean
                    .strip_prefix(package_name)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    fn extract_pid_from_session_line(line: &str) -> Option<i32> {
        if let Some(session_part) = line.split("mSession=").nth(1) {
            let content_start = session_part.find('{')? + 1;
            let content_end = session_part.find('}')?;
            if content_end > content_start {
                let content = &session_part[content_start..content_end];
                let pid_part = content.split_whitespace().nth(1)?;
                let pid_str = pid_part.split(':').next()?;
                if let Ok(pid) = pid_str.parse::<i32>() {
                    return Some(pid);
                }
            }
        }

        // Android 17 alternative dump line format: `pid=<pid>` or `mOwnerPid=<pid>`.
        for key in ["mOwnerPid=", "pid="] {
            if let Some(after) = line.split(key).nth(1) {
                let pid_str = after
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .unwrap_or_default();
                if let Ok(pid) = pid_str.parse::<i32>() {
                    if pid > 0 {
                        return Some(pid);
                    }
                }
            }
        }

        None
    }

    // Modern Parser (Android 17+ / resilient Android 16+)
    // Scans all matching `Window #` sections rather than aborting on the first
    // window block that lacks `mSession=`, and avoids Splash Screen / prefix collisions.
    fn parse_a17_format(dump: &str, package_name: &str) -> Option<i32> {
        let mut in_target_window_section = false;
        for line in dump.lines() {
            if line.contains("Window #") {
                in_target_window_section = Self::window_header_matches_package(line, package_name);
                continue;
            }

            if in_target_window_section {
                if let Some(pid) = Self::extract_pid_from_session_line(line) {
                    return Some(pid);
                }
            }
        }
        None
    }

    // Modern Parser (Android 16)
    // Parses the PID from the `WINDOW MANAGER WINDOWS` section.
    fn parse_a16_format(dump: &str, package_name: &str) -> Option<i32> {
        let mut in_target_window_section = false;
        for line in dump.lines() {
            if in_target_window_section {
                if line.contains("mSession=") {
                    let session_part = line.split("mSession=").nth(1)?;
                    let content_start = session_part.find('{')? + 1;
                    let content_end = session_part.find('}')?;
                    let content = &session_part[content_start..content_end];
                    let pid_part = content.split_whitespace().nth(1)?;
                    let pid_str = pid_part.split(':').next()?;
                    return pid_str.parse::<i32>().ok();
                }

                if line.contains("Window #") {
                    in_target_window_section = line.contains(package_name);
                }
            } else if line.contains("Window #") && line.contains(package_name) {
                in_target_window_section = true;
            }
        }
        None
    }

    // Legacy Parser (Android 15 and older)
    // Parses the PID from the `WINDOW MANAGER SESSIONS` section.
    fn parse_a15_format(dump: &str, package_name: &str) -> Option<i32> {
        let mut last_pid_found: Option<i32> = None;
        for line in dump.lines() {
            if line.starts_with("  Session Session{") {
                let content_start = line.find('{')? + 1;
                let content_end = line.find('}')?;
                let content = &line[content_start..content_end];
                let pid_part = content.split_whitespace().nth(1)?;
                let pid_str = pid_part.split(':').next()?;
                last_pid_found = pid_str.parse::<i32>().ok();
            }

            let trimmed_line = line.trim();
            if trimmed_line.starts_with("mPackageName=")
                && let Some(pkg) = trimmed_line.split('=').nth(1)
                && pkg == package_name
            {
                return last_pid_found;
            }
        }
        None
    }

    // Final Android 17+ safety net: resolve PID directly from `/proc/<pid>/cmdline`
    // if an OEM Android 17 build omits `mSession=` from `dumpsys window visible-apps`.
    fn resolve_pid_from_proc(package_name: &str) -> Option<i32> {
        let entries = fs::read_dir("/proc").ok()?;
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            if pid <= 0 {
                continue;
            }
            let Ok(cmdline) = fs::read_to_string(entry.path().join("cmdline")) else {
                continue;
            };
            let proc_name = cmdline
                .split('\0')
                .next()
                .unwrap_or_default()
                .trim();
            if proc_name == package_name {
                return Some(pid);
            }
        }
        None
    }
}

pub struct TopAppsWatcher {
    windows_dumper: Dumpsys,
    cache: WindowsInfo,
    last_refresh: Instant,
}

impl TopAppsWatcher {
    pub fn new() -> Self {
        let windows_dumper = Self::connect_window_service();

        Self {
            windows_dumper,
            cache: WindowsInfo::default(),
            last_refresh: Instant::now(),
        }
    }

    fn connect_window_service() -> Dumpsys {
        loop {
            match Dumpsys::new("window") {
                Some(d) => break d,
                None => std::thread::sleep(Duration::from_secs(1)),
            }
        }
    }

    pub fn topapp_pids(&mut self) -> &Vec<i32> {
        &self.cache().pids
    }

    pub fn visible_freeform_window(&mut self) -> bool {
        self.cache().visible_freeform_window
    }

    fn dump_windows(&mut self) -> String {
        let mut consecutive_failures: u32 = 0;
        loop {
            if let Ok(dump) = self.windows_dumper.dump(&["visible-apps"]) {
                if !dump.trim().is_empty() {
                    return dump;
                }
            }

            consecutive_failures += 1;

            // Android 17 fallback: if `visible-apps` fails or returns empty over
            // binder_ndk, try `windows` and CLI `dumpsys window visible-apps`.
            if let Ok(dump) = self.windows_dumper.dump(&["windows"]) {
                if !dump.trim().is_empty() {
                    return dump;
                }
            }

            if let Ok(output) = Command::new("dumpsys")
                .args(["window", "visible-apps"])
                .output()
            {
                if output.status.success() {
                    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                    if !stdout.trim().is_empty() {
                        return stdout;
                    }
                }
            }

            if consecutive_failures >= 3 {
                warn!("Reconnecting window binder service after {consecutive_failures} dump failures");
                self.windows_dumper = Self::connect_window_service();
                consecutive_failures = 0;
            } else {
                error!("Failed to dump windows, retrying");
            }

            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn cache(&mut self) -> &WindowsInfo {
        if self.last_refresh.elapsed() > REFRESH_TIME {
            let dump = self.dump_windows();
            self.cache = WindowsInfo::new(&dump);

            self.last_refresh = Instant::now();
        }

        &self.cache
    }
}

#[cfg(test)]
mod tests {
    use super::WindowsInfo;

    #[test]
    fn parses_android17_multi_window_skipping_splash_screen() {
        let dump = "\
  mFocusedApp=ActivityRecord{abc u0 com.example.game/.MainActivity t42}
  Window #0 Window{111 u0 Splash Screen com.example.game}:
    mSession=Session{aaa 1000:1000}
  Window #1 Window{222 u0 com.example.game.helper/com.example.game.helper.Overlay}:
    mSession=Session{bbb 2001:10200}
  Window #2 Window{333 u0 com.example.game/com.example.game.MainActivity}:
    mSession=Session{ccc 4321:10250}
";
        let info = WindowsInfo::new(dump);
        assert_eq!(info.pids, vec![4321]);
        assert!(!info.visible_freeform_window);
    }

    #[test]
    fn parses_android17_current_focus_and_owner_pid() {
        let dump = "\
  mCurrentFocus=Window{444 u0 com.example.game/com.example.game.MainActivity}
  Window #0 Window{444 u0 com.example.game/com.example.game.MainActivity}:
    mOwnerPid=9876 mOwnerUid=10300
";
        let info = WindowsInfo::new(dump);
        assert_eq!(info.pids, vec![9876]);
    }

    #[test]
    fn detects_android17_desktop_freeform_mode() {
        let dump = "\
  mFocusedApp=ActivityRecord{abc u0 com.example.game/.MainActivity t42}
  Window #0 Window{333 u0 com.example.game/com.example.game.MainActivity}:
    mSession=Session{ccc 4321:10250}
    windowingMode=WINDOWING_MODE_FREEFORM
";
        let info = WindowsInfo::new(dump);
        assert!(info.visible_freeform_window);
    }
}
