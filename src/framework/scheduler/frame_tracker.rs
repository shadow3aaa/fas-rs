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

//! Frame-time tracker with automatic Android 17+ (`libgui.so` symbol change) support.
//!
//! On Android 12-16, `frame_analyzer::Analyzer` attaches an eBPF uprobe to
//! `/system/lib64/libgui.so` using hardcoded C++ mangled `Surface::queueBuffer`
//! symbols. On Android 17 (API 37), those legacy mangled symbols were removed
//! from `libgui.so`.
//!
//! `FrameTracker` inspects `/system/lib64/libgui.so` at startup:
//! - If a legacy symbol exists and `frame_analyzer::Analyzer` initializes cleanly,
//!   it uses the original eBPF backend with zero behavioral change.
//! - Otherwise (Android 17+ or custom ROMs with modified `libgui.so` ABI), it
//!   dynamically resolves the active `Surface::queueBuffer` / `hook_queueBuffer`
//!   ELF64 symbol offset and attaches a kernel `perf_event_open` uprobe directly,
//!   delivering the exact same `(pid, Duration)` frametime stream to `Looper`.

use std::{
    collections::{HashMap, VecDeque},
    ffi::CString,
    fs,
    io::{Error as IoError, ErrorKind},
    mem,
    os::fd::RawFd,
    path::{Path, PathBuf},
    ptr,
    sync::atomic::{AtomicU64, Ordering, fence},
    time::Duration,
};

use frame_analyzer::Analyzer;
use log::{info, warn};

use crate::framework::error::Result;

const DEFAULT_LIBGUI_PATH: &str = "/system/lib64/libgui.so";
const UPROBE_PMU_TYPE_PATH: &str = "/sys/bus/event_source/devices/uprobe/type";

/// Legacy mangled symbols expected by `frame-analyzer` 0.3.4 (Android 12-16).
const LEGACY_QUEUE_BUFFER_SYMBOLS: &[&str] = &[
    "_ZN7android7Surface11queueBufferEP19ANativeWindowBufferiPNS_24SurfaceQueueBufferOutputE",
    "_ZN7android7Surface11queueBufferEP19ANativeWindowBufferi",
];

/// Priority-ordered symbol prefixes for Android 17+ dynamic resolution.
const DYNAMIC_SYMBOL_CANDIDATES: &[&str] = &[
    // Exact legacy symbols first (in case only eBPF init failed).
    "_ZN7android7Surface11queueBufferEP19ANativeWindowBufferiPNS_24SurfaceQueueBufferOutputE",
    "_ZN7android7Surface11queueBufferEP19ANativeWindowBufferi",
    // Android 17+ Surface::queueBuffer(ANativeWindowBuffer*, ...) overloads.
    "_ZN7android7Surface11queueBufferEP19ANativeWindowBuffer",
    // Any other Surface::queueBuffer overload (excluding batch queueBuffers).
    "_ZN7android7Surface11queueBufferE",
    // Stable ANativeWindow::queueBuffer C-ABI hook in libgui.so (Surface.cpp).
    "_ZN7android7Surface16hook_queueBufferEP13ANativeWindowP19ANativeWindowBufferi",
    "_ZN7android7Surface16hook_queueBufferE",
    // Internal Surface::queueBufferInternal trampoline.
    "_ZN7android7Surface19queueBufferInternalE",
    // BufferQueueProducer fallback.
    "_ZN7android19BufferQueueProducer11queueBufferE",
];

// Linux perf_event ABI constants (aarch64 / generic Linux 5.8+).
const PERF_SAMPLE_TID: u64 = 1 << 1;
const PERF_SAMPLE_TIME: u64 = 1 << 2;
const PERF_RECORD_SAMPLE: u32 = 9;
const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;
const PERF_EVENT_IOC_ENABLE: libc::c_ulong = 0x2400;
const PERF_EVENT_IOC_DISABLE: libc::c_ulong = 0x2401;

// Perf ring buffer layout: 1 metadata page + 16 data pages (64 KiB on 4K pages).
const RING_DATA_PAGES: usize = 16;

#[repr(C)]
#[derive(Clone, Copy)]
struct PerfEventAttr {
    type_: u32,
    size: u32,
    config: u64,
    sample_period_or_freq: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events_or_watermark: u32,
    bp_type: u32,
    config1: u64,
    config2: u64,
    branch_sample_type: u64,
    sample_regs_user: u64,
    sample_stack_user: u32,
    clockid: i32,
    sample_regs_intr: u64,
    aux_watermark: u32,
    sample_max_stack: u16,
    __reserved_2: u16,
    aux_sample_size: u32,
    __reserved_3: u32,
    sig_data: u64,
    config3: u64,
}

impl Default for PerfEventAttr {
    fn default() -> Self {
        // SAFETY: Zero-initialized `perf_event_attr` is valid per Linux ABI.
        unsafe { mem::zeroed() }
    }
}

#[repr(C)]
struct PerfEventMmapPage {
    version: u32,
    compat_version: u32,
    lock: u32,
    index: u32,
    offset: i64,
    time_enabled: u64,
    time_running: u64,
    capabilities: u64,
    pmc_width: u16,
    time_shift: u16,
    time_mult: u32,
    time_offset: u64,
    time_zero: u64,
    size: u32,
    __reserved_1: u32,
    time_cycles: u64,
    time_mask: u64,
    __reserved: [u8; 116 * 8],
    data_head: AtomicU64,
    data_tail: AtomicU64,
    data_offset: u64,
    data_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PerfEventHeader {
    type_: u32,
    misc: u16,
    size: u16,
}

/// Resolved ELF64 symbol target inside a shared library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSymbol {
    pub lib_path: PathBuf,
    pub symbol_name: String,
    pub file_offset: u64,
}

struct PerfUprobeHandle {
    fd: RawFd,
    mmap_ptr: *mut libc::c_void,
    mmap_len: usize,
    page_size: usize,
    last_timestamp_ns: Option<u64>,
}

impl PerfUprobeHandle {
    fn open(pmu_type: u32, lib_path: &Path, file_offset: u64, pid: i32) -> std::io::Result<Self> {
        let path_cstr = CString::new(lib_path.as_os_str().as_encoded_bytes())
            .map_err(|e| IoError::new(ErrorKind::InvalidInput, e))?;

        let mut attr = PerfEventAttr::default();
        attr.type_ = pmu_type;
        attr.size = u32::try_from(mem::size_of::<PerfEventAttr>()).unwrap_or(136);
        attr.sample_period_or_freq = 1;
        attr.sample_type = PERF_SAMPLE_TID | PERF_SAMPLE_TIME;
        // flags bit layout (little-endian Linux uapi/linux/perf_event.h):
        // bit 0: disabled = 1
        // bit 1: inherit  = 1 (track RenderThread / Vulkan worker threads of PID)
        // bit 25: use_clockid = 1 (monotonic timestamps matching frametime deltas, verified against <linux/perf_event.h>)
        attr.flags = (1 << 0) | (1 << 1) | (1 << 25);
        attr.wakeup_events_or_watermark = 1;
        attr.config1 = path_cstr.as_ptr() as u64;
        attr.config2 = file_offset;
        attr.clockid = libc::CLOCK_MONOTONIC;

        // SAFETY: `SYS_perf_event_open` is invoked with a valid `PerfEventAttr`
        // pointer and null-terminated `path_cstr` whose lifetime spans the syscall.
        #[allow(clippy::cast_possible_truncation)]
        let fd = unsafe {
            libc::syscall(
                libc::SYS_perf_event_open,
                ptr::addr_of!(attr),
                pid,
                -1_i32,
                -1_i32,
                PERF_FLAG_FD_CLOEXEC,
            ) as RawFd
        };
        if fd < 0 {
            return Err(IoError::last_os_error());
        }

        // SAFETY: `sysconf(_SC_PAGESIZE)` is a standard read-only POSIX query.
        let page_size = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .unwrap_or(4096)
            .max(4096);
        let mmap_len = page_size * (1 + RING_DATA_PAGES);

        // SAFETY: Mapping the perf ring buffer for `fd` with standard RW shared flags.
        let mmap_ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                mmap_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if mmap_ptr == libc::MAP_FAILED {
            let err = IoError::last_os_error();
            // SAFETY: `fd` is valid and owned by us.
            unsafe {
                libc::close(fd);
            }
            return Err(err);
        }

        // SAFETY: Enabling the perf event on our owned `fd`.
        #[allow(clippy::cast_possible_truncation)]
        let rc = unsafe { libc::ioctl(fd, PERF_EVENT_IOC_ENABLE as _, 0) };
        if rc < 0 {
            let err = IoError::last_os_error();
            // SAFETY: Cleaning up owned mmap and fd on failure.
            unsafe {
                libc::munmap(mmap_ptr, mmap_len);
                libc::close(fd);
            }
            return Err(err);
        }

        Ok(Self {
            fd,
            mmap_ptr,
            mmap_len,
            page_size,
            last_timestamp_ns: None,
        })
    }

    fn drain_samples(&mut self, expected_pid: i32, out: &mut VecDeque<(i32, Duration)>) {
        // SAFETY: `mmap_ptr` points to a valid `PerfEventMmapPage` for the lifetime of `Self`.
        let meta = unsafe { &*self.mmap_ptr.cast::<PerfEventMmapPage>() };
        let data_size = if meta.data_size > 0 {
            usize::try_from(meta.data_size).unwrap_or(self.page_size * RING_DATA_PAGES)
        } else {
            self.page_size * RING_DATA_PAGES
        };
        let data_offset = if meta.data_offset > 0 {
            usize::try_from(meta.data_offset).unwrap_or(self.page_size)
        } else {
            self.page_size
        };
        let ring_mask = data_size - 1;
        // SAFETY: Data region starts at `mmap_ptr + data_offset` and has length `data_size`.
        let data_base = unsafe { self.mmap_ptr.cast::<u8>().add(data_offset) };

        let head = meta.data_head.load(Ordering::Acquire);
        let mut tail = meta.data_tail.load(Ordering::Relaxed);
        let hdr_size = mem::size_of::<PerfEventHeader>() as u64;

        let mut scratch = [0u8; 64];

        while tail + hdr_size <= head {
            let mut hdr_bytes = [0u8; mem::size_of::<PerfEventHeader>()];
            read_ring_bytes(data_base, ring_mask, tail, &mut hdr_bytes);
            // SAFETY: `PerfEventHeader` is plain-old-data with matching size.
            let hdr: PerfEventHeader = unsafe { mem::transmute(hdr_bytes) };
            let record_size = u64::from(hdr.size);
            if record_size < hdr_size || tail + record_size > head {
                tail = head;
                break;
            }

            if hdr.type_ == PERF_RECORD_SAMPLE {
                // Payload for PERF_SAMPLE_TID | PERF_SAMPLE_TIME:
                // u32 pid, u32 tid, u64 time (16 bytes total).
                let payload_len = usize::try_from(record_size - hdr_size).unwrap_or(0);
                if payload_len >= 16 && payload_len <= scratch.len() {
                    read_ring_bytes(data_base, ring_mask, tail + hdr_size, &mut scratch[..16]);
                    let sample_pid =
                        i32::from_ne_bytes([scratch[0], scratch[1], scratch[2], scratch[3]]);
                    let ts_ns = u64::from_ne_bytes([
                        scratch[8],
                        scratch[9],
                        scratch[10],
                        scratch[11],
                        scratch[12],
                        scratch[13],
                        scratch[14],
                        scratch[15],
                    ]);

                    let pid = if sample_pid > 0 {
                        sample_pid
                    } else {
                        expected_pid
                    };

                    if let Some(prev_ns) = self.last_timestamp_ns {
                        if ts_ns > prev_ns {
                            let delta_ns = ts_ns - prev_ns;
                            out.push_back((pid, Duration::from_nanos(delta_ns)));
                        }
                    }
                    self.last_timestamp_ns = Some(ts_ns);
                }
            }

            tail += record_size;
        }

        fence(Ordering::Release);
        meta.data_tail.store(tail, Ordering::Release);
    }
}

impl Drop for PerfUprobeHandle {
    fn drop(&mut self) {
        // SAFETY: Disable perf event, unmap ring buffer, and close owned file descriptor.
        unsafe {
            #[allow(clippy::cast_possible_truncation)]
            let _ = libc::ioctl(self.fd, PERF_EVENT_IOC_DISABLE as _, 0);
            libc::munmap(self.mmap_ptr, self.mmap_len);
            libc::close(self.fd);
        }
    }
}

fn read_ring_bytes(base: *const u8, mask: usize, offset: u64, dst: &mut [u8]) {
    let start = usize::try_from(offset).unwrap_or(0) & mask;
    let ring_len = mask + 1;
    let first_len = dst.len().min(ring_len - start);
    // SAFETY: Caller guarantees `base` points to a power-of-two ring of `ring_len` bytes.
    unsafe {
        ptr::copy_nonoverlapping(base.add(start), dst.as_mut_ptr(), first_len);
        if first_len < dst.len() {
            ptr::copy_nonoverlapping(
                base,
                dst.as_mut_ptr().add(first_len),
                dst.len() - first_len,
            );
        }
    }
}

/// Dynamic kernel uprobe analyzer for Android 17+ (`libgui.so` ABI-independent).
struct DynamicUprobeAnalyzer {
    pmu_type: u32,
    default_target: Option<ResolvedSymbol>,
    attached: HashMap<i32, PerfUprobeHandle>,
    pending: VecDeque<(i32, Duration)>,
}

impl DynamicUprobeAnalyzer {
    fn new() -> std::io::Result<Self> {
        let pmu_type_str = fs::read_to_string(UPROBE_PMU_TYPE_PATH)?;
        let pmu_type = pmu_type_str
            .trim()
            .parse::<u32>()
            .map_err(|e| IoError::new(ErrorKind::InvalidData, e))?;

        let default_target = resolve_libgui_symbol(Path::new(DEFAULT_LIBGUI_PATH)).ok();
        if let Some(ref sym) = default_target {
            info!(
                "Android 17+ dynamic uprobe resolved {} @ {:#x} in {}",
                sym.symbol_name,
                sym.file_offset,
                sym.lib_path.display()
            );
        } else {
            warn!(
                "Could not pre-resolve symbol in {DEFAULT_LIBGUI_PATH}; will resolve per-process via /proc/<pid>/maps"
            );
        }

        Ok(Self {
            pmu_type,
            default_target,
            attached: HashMap::new(),
            pending: VecDeque::new(),
        })
    }

    fn attach_app(&mut self, pid: i32) -> std::io::Result<()> {
        if self.attached.contains_key(&pid) {
            return Ok(());
        }

        let target = find_process_libgui_path(pid)
            .and_then(|p| resolve_libgui_symbol(&p).ok())
            .or_else(|| self.default_target.clone())
            .ok_or_else(|| {
                IoError::new(
                    ErrorKind::NotFound,
                    "Failed to resolve Surface::queueBuffer symbol in libgui.so",
                )
            })?;

        let handle = PerfUprobeHandle::open(self.pmu_type, &target.lib_path, target.file_offset, pid)?;
        info!(
            "Attached dynamic uprobe to pid {pid} ({} @ {:#x})",
            target.symbol_name, target.file_offset
        );
        self.attached.insert(pid, handle);
        Ok(())
    }

    fn detach_app(&mut self, pid: i32) {
        self.attached.remove(&pid);
    }

    fn detach_apps(&mut self) {
        self.attached.clear();
        self.pending.clear();
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Option<(i32, Duration)> {
        if let Some(item) = self.pending.pop_front() {
            return Some(item);
        }

        if self.attached.is_empty() {
            std::thread::sleep(timeout);
            return None;
        }

        let mut pollfds: Vec<libc::pollfd> = self
            .attached
            .values()
            .map(|h| libc::pollfd {
                fd: h.fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();

        let timeout_ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: `pollfds` is a valid mutable slice of `libc::pollfd`.
        let ready = unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                timeout_ms,
            )
        };

        if ready <= 0 {
            return None;
        }

        let ready_fds: Vec<RawFd> = pollfds
            .iter()
            .filter(|p| (p.revents & libc::POLLIN) != 0)
            .map(|p| p.fd)
            .collect();

        for (&pid, handle) in &mut self.attached {
            if ready_fds.contains(&handle.fd) {
                handle.drain_samples(pid, &mut self.pending);
            }
        }

        self.pending.pop_front()
    }
}

enum Backend {
    /// Original `frame-analyzer` eBPF backend (Android 12-16).
    LegacyEbpf(Analyzer),
    /// Dynamic ELF64 + `perf_event_open` uprobe backend (Android 17+ / fallback).
    DynamicUprobe(DynamicUprobeAnalyzer),
}

/// Unified frame-time tracker used by `Scheduler` and `Looper`.
pub struct FrameTracker {
    backend: Backend,
}

impl FrameTracker {
    pub fn new() -> Result<Self> {
        let legacy_symbol_present = has_legacy_queue_buffer_symbol(Path::new(DEFAULT_LIBGUI_PATH));

        if legacy_symbol_present {
            match Analyzer::new() {
                Ok(analyzer) => {
                    info!("Using frame-analyzer eBPF backend (legacy libgui.so symbol detected)");
                    return Ok(Self {
                        backend: Backend::LegacyEbpf(analyzer),
                    });
                }
                Err(e) => {
                    warn!("Legacy frame-analyzer eBPF init failed ({e}), falling back to Android 17+ dynamic uprobe backend");
                }
            }
        } else {
            info!(
                "Legacy Surface::queueBuffer symbols absent in {DEFAULT_LIBGUI_PATH} (Android 17+ ABI detected); activating dynamic uprobe backend"
            );
        }

        let dynamic = DynamicUprobeAnalyzer::new()?;
        Ok(Self {
            backend: Backend::DynamicUprobe(dynamic),
        })
    }

    pub fn attach_app(&mut self, pid: i32) -> Result<()> {
        match &mut self.backend {
            Backend::LegacyEbpf(analyzer) => {
                if let Err(e) = analyzer.attach_app(pid) {
                    warn!(
                        "Legacy eBPF attach_app({pid}) failed ({e}); switching to Android 17+ dynamic uprobe backend"
                    );
                    let mut dynamic = DynamicUprobeAnalyzer::new()?;
                    dynamic.attach_app(pid)?;
                    self.backend = Backend::DynamicUprobe(dynamic);
                }
                Ok(())
            }
            Backend::DynamicUprobe(analyzer) => {
                analyzer.attach_app(pid)?;
                Ok(())
            }
        }
    }

    pub fn detach_app(&mut self, pid: i32) -> Result<()> {
        match &mut self.backend {
            Backend::LegacyEbpf(analyzer) => {
                analyzer.detach_app(pid)?;
                Ok(())
            }
            Backend::DynamicUprobe(analyzer) => {
                analyzer.detach_app(pid);
                Ok(())
            }
        }
    }

    pub fn detach_apps(&mut self) {
        match &mut self.backend {
            Backend::LegacyEbpf(analyzer) => analyzer.detach_apps(),
            Backend::DynamicUprobe(analyzer) => analyzer.detach_apps(),
        }
    }

    pub fn recv_timeout(&mut self, timeout: Duration) -> Option<(i32, Duration)> {
        match &mut self.backend {
            Backend::LegacyEbpf(analyzer) => analyzer.recv_timeout(timeout),
            Backend::DynamicUprobe(analyzer) => analyzer.recv_timeout(timeout),
        }
    }
}

/// Checks whether `lib_path` exports any of the legacy symbols expected by `frame-analyzer` 0.3.4.
fn has_legacy_queue_buffer_symbol(lib_path: &Path) -> bool {
    let Ok(bytes) = fs::read(lib_path) else {
        return false;
    };
    let Ok(symbols) = parse_elf64_exported_functions(&bytes) else {
        return false;
    };
    symbols
        .iter()
        .any(|(name, _)| LEGACY_QUEUE_BUFFER_SYMBOLS.contains(&name.as_str()))
}

/// Finds the actual mapped `libgui.so` path for `pid` via `/proc/<pid>/maps`.
fn find_process_libgui_path(pid: i32) -> Option<PathBuf> {
    let maps = fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    for line in maps.lines() {
        if let Some(path_part) = line.split_whitespace().nth(5) {
            if path_part.ends_with("/libgui.so") && Path::new(path_part).exists() {
                return Some(PathBuf::from(path_part));
            }
        }
    }
    None
}

/// Resolves the best `Surface::queueBuffer` / `hook_queueBuffer` symbol and ELF file offset.
pub fn resolve_libgui_symbol(lib_path: &Path) -> std::io::Result<ResolvedSymbol> {
    let bytes = fs::read(lib_path)?;
    let (symbol_name, file_offset) = select_queue_buffer_symbol_from_elf(&bytes)?;
    Ok(ResolvedSymbol {
        lib_path: lib_path.to_path_buf(),
        symbol_name,
        file_offset,
    })
}

/// Selects the highest-priority `queueBuffer` symbol from raw ELF64 bytes.
fn select_queue_buffer_symbol_from_elf(bytes: &[u8]) -> std::io::Result<(String, u64)> {
    let funcs = parse_elf64_exported_functions(bytes)?;

    for candidate in DYNAMIC_SYMBOL_CANDIDATES {
        // Exact match first.
        if let Some((name, offset)) = funcs.iter().find(|(n, _)| n == candidate) {
            return Ok((name.clone(), *offset));
        }
        // Prefix match for versioned/new-parameter overloads (skip batch `queueBuffers`).
        if let Some((name, offset)) = funcs.iter().find(|(n, _)| {
            n.starts_with(candidate) && !n.contains("12queueBuffers")
        }) {
            return Ok((name.clone(), *offset));
        }
    }

    Err(IoError::new(
        ErrorKind::NotFound,
        "No compatible Surface::queueBuffer symbol found in ELF64 binary",
    ))
}

/// Minimal, zero-dependency ELF64 `.dynsym` + `PT_LOAD` parser for aarch64 shared libraries.
/// Returns `(symbol_name, file_offset)` for every defined exported `STT_FUNC` symbol.
fn parse_elf64_exported_functions(bytes: &[u8]) -> std::io::Result<Vec<(String, u64)>> {
    const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
    const ELFCLASS64: u8 = 2;
    const ELFDATA2LSB: u8 = 1;
    const PT_LOAD: u32 = 1;
    const SHT_DYNSYM: u32 = 11;
    const STT_FUNC: u8 = 2;
    const SHN_UNDEF: u16 = 0;

    if bytes.len() < 64 || &bytes[0..4] != ELF_MAGIC {
        return Err(IoError::new(ErrorKind::InvalidData, "Not an ELF binary"));
    }
    if bytes[4] != ELFCLASS64 || bytes[5] != ELFDATA2LSB {
        return Err(IoError::new(
            ErrorKind::InvalidData,
            "Only 64-bit little-endian ELF binaries are supported",
        ));
    }

    let e_phoff = read_u64_le(bytes, 32)?;
    let e_shoff = read_u64_le(bytes, 40)?;
    let e_phentsize = u64::from(read_u16_le(bytes, 54)?);
    let e_phnum = u64::from(read_u16_le(bytes, 56)?);
    let e_shentsize = u64::from(read_u16_le(bytes, 58)?);
    let e_shnum = u64::from(read_u16_le(bytes, 60)?);

    // Collect PT_LOAD segments for virtual-address -> file-offset translation.
    let mut load_segments = Vec::new();
    for i in 0..e_phnum {
        let ph = usize::try_from(e_phoff + i * e_phentsize)
            .map_err(|_| IoError::new(ErrorKind::InvalidData, "phoff overflow"))?;
        if ph + 56 > bytes.len() {
            break;
        }
        let p_type = read_u32_le(bytes, ph)?;
        if p_type == PT_LOAD {
            let p_offset = read_u64_le(bytes, ph + 8)?;
            let p_vaddr = read_u64_le(bytes, ph + 16)?;
            let p_filesz = read_u64_le(bytes, ph + 32)?;
            load_segments.push((p_vaddr, p_offset, p_filesz));
        }
    }

    let vaddr_to_file_offset = |vaddr: u64| -> Option<u64> {
        for &(p_vaddr, p_offset, p_filesz) in &load_segments {
            if vaddr >= p_vaddr && vaddr < p_vaddr.saturating_add(p_filesz) {
                return Some(vaddr - p_vaddr + p_offset);
            }
        }
        None
    };

    // Locate SHT_DYNSYM and its linked SHT_STRTAB (.dynstr).
    let mut results = Vec::new();
    for i in 0..e_shnum {
        let sh = usize::try_from(e_shoff + i * e_shentsize)
            .map_err(|_| IoError::new(ErrorKind::InvalidData, "shoff overflow"))?;
        if sh + 64 > bytes.len() {
            break;
        }
        let sh_type = read_u32_le(bytes, sh + 4)?;
        if sh_type != SHT_DYNSYM {
            continue;
        }

        let sym_offset = usize::try_from(read_u64_le(bytes, sh + 24)?)
            .map_err(|_| IoError::new(ErrorKind::InvalidData, "sym offset overflow"))?;
        let sym_size = usize::try_from(read_u64_le(bytes, sh + 32)?)
            .map_err(|_| IoError::new(ErrorKind::InvalidData, "sym size overflow"))?;
        let strtab_idx = u64::from(read_u32_le(bytes, sh + 40)?);
        let sym_entsize = usize::try_from(read_u64_le(bytes, sh + 56)?)
            .unwrap_or(24)
            .max(24);

        if strtab_idx >= e_shnum {
            continue;
        }
        let str_sh = usize::try_from(e_shoff + strtab_idx * e_shentsize)
            .map_err(|_| IoError::new(ErrorKind::InvalidData, "strtab shoff overflow"))?;
        if str_sh + 64 > bytes.len() {
            continue;
        }
        let str_offset = usize::try_from(read_u64_le(bytes, str_sh + 24)?)
            .map_err(|_| IoError::new(ErrorKind::InvalidData, "strtab offset overflow"))?;
        let str_size = usize::try_from(read_u64_le(bytes, str_sh + 32)?)
            .map_err(|_| IoError::new(ErrorKind::InvalidData, "strtab size overflow"))?;
        if str_offset.saturating_add(str_size) > bytes.len() {
            continue;
        }
        let strtab = &bytes[str_offset..str_offset + str_size];

        let mut pos = sym_offset;
        let end = sym_offset.saturating_add(sym_size).min(bytes.len());
        while pos + 24 <= end {
            let st_name = usize::try_from(read_u32_le(bytes, pos)?).unwrap_or(usize::MAX);
            let st_info = bytes[pos + 4];
            let st_shndx = read_u16_le(bytes, pos + 6)?;
            let st_value = read_u64_le(bytes, pos + 8)?;

            let sym_type = st_info & 0x0f;
            if sym_type == STT_FUNC && st_shndx != SHN_UNDEF && st_value != 0 && st_name < strtab.len() {
                let tail = &strtab[st_name..];
                if let Some(nul) = tail.iter().position(|&b| b == 0) {
                    if let Ok(name) = std::str::from_utf8(&tail[..nul]) {
                        if let Some(file_offset) = vaddr_to_file_offset(st_value) {
                            results.push((name.to_string(), file_offset));
                        }
                    }
                }
            }
            pos += sym_entsize;
        }
    }

    Ok(results)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> std::io::Result<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| IoError::new(ErrorKind::UnexpectedEof, "ELF truncated (u16)"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> std::io::Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| IoError::new(ErrorKind::UnexpectedEof, "ELF truncated (u32)"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(bytes: &[u8], offset: usize) -> std::io::Result<u64> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| IoError::new(ErrorKind::UnexpectedEof, "ELF truncated (u64)"))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}
