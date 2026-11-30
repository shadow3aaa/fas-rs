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
    collections::HashMap,
    ffi::CString,
    fs::{self, set_permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
    ptr,
};

use libc::{MS_BIND, MS_REC, mount, umount, umount2};

use crate::framework::error::Result;

fn mask_file_path(value: &str) -> String {
    // Modern Android 15-17 A/B devices often lack a writable `/cache` partition.
    // Prefer `/dev/fas_rs` (tmpfs, always writable when the daemon runs) and fall
    // back to `/cache` if needed.
    let dev_dir = Path::new("/dev/fas_rs");
    if dev_dir.is_dir() {
        return format!("/dev/fas_rs/.mount_mask_{value}");
    }
    format!("/cache/mount_mask_{value}")
}

fn lock_value<P, S>(path: P, value: S)
where
    P: AsRef<Path>,
    S: AsRef<str>,
{
    let value = value.as_ref();
    let path = path.as_ref();

    if !path.exists() {
        return;
    }

    let path_str = path.display().to_string();
    let mount_path = mask_file_path(value);

    let _ = unmount(&path_str);
    let _ = set_permissions(path, PermissionsExt::from_mode(0o644));
    let _ = fs::write(&path_str, value);
    let _ = set_permissions(path, PermissionsExt::from_mode(0o444));
    if fs::write(&mount_path, value).is_ok() {
        let _ = mount_bind(&mount_path, &path_str);
    }
}

fn mount_bind(src_path: &str, dest_path: &str) -> Result<()> {
    let src_path = CString::new(src_path)?;
    let dest_path = CString::new(dest_path)?;

    unsafe {
        umount2(dest_path.as_ptr(), libc::MNT_DETACH);

        if mount(
            src_path.as_ptr().cast(),
            dest_path.as_ptr().cast(),
            ptr::null(),
            MS_BIND | MS_REC,
            ptr::null(),
        ) != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }

    Ok(())
}

fn unmount(file_system: &str) -> Result<()> {
    let path = CString::new(file_system)?;
    if unsafe { umount(path.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

macro_rules! lock_values {
    ($map: expr, ($($path: literal),*), $value: literal) => {
        $(
            if let Ok(last_value) = fs::read_to_string($path) {
                $map.insert($path, last_value);
            }

            lock_value($path, $value);
        )*
    }
}

pub struct Cleaner {
    map: HashMap<&'static str, String>,
}

impl Cleaner {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
        }
    }

    pub fn cleanup(&mut self) {
        lock_values!(
            self.map,
            (
                "/sys/module/mtk_fpsgo/parameters/perfmgr_enable",
                "/sys/module/perfmgr/parameters/perfmgr_enable",
                "/sys/module/perfmgr_policy/parameters/perfmgr_enable",
                "/sys/module/perfmgr_mtk/parameters/perfmgr_enable",
                "/sys/module/migt/parameters/glk_fbreak_enable"
            ),
            "0"
        );

        lock_values!(
            self.map,
            (
                "/sys/module/migt/parameters/glk_disable",
                "/proc/game_opt/disable_cpufreq_limit"
            ),
            "1"
        );
    }

    pub fn undo_cleanup(&self) {
        for (path, value) in &self.map {
            let _ = unmount(path);
            let _ = fs::write(path, value);
        }
    }
}
