use std::collections::HashMap;
use std::ffi::CStr;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use libc::{c_int, c_void, pid_t};
use resource_core::grouping::is_runtime_process;
use resource_core::{Pid, ProcessInfo, ProcessMetrics, ProcessSnapshot, SystemMetrics};

use crate::traits::{SystemCollector, TelemetryError};
use super::ffi::*;

pub struct MacOsCollector {
    /// Mach absolute-time units → nanoseconds (125/3 on Apple Silicon, 1/1 on Intel).
    timebase: (u64, u64),
    /// Our own user ID: macOS only lets us read the details of our own processes.
    uid: u32,
    /// Command lines and working folders, read once per program because they rarely
    /// change. The start time tells a reused PID apart; the name and path, a process that
    /// replaced itself with another program (`sh -c "next dev"`).
    details: Mutex<HashMap<Pid, Details>>,
}

struct Details {
    started_us: u64,
    name: String,
    exec_path: Option<PathBuf>,
    command_line: Vec<String>,
    working_directory: Option<PathBuf>,
}

impl Default for MacOsCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsCollector {
    pub fn new() -> Self {
        let mut info = mach2::mach_time::mach_timebase_info { numer: 1, denom: 1 };
        let ok = unsafe { mach2::mach_time::mach_timebase_info(&mut info) } == 0 && info.denom != 0;
        let timebase = if ok { (info.numer as u64, info.denom as u64) } else { (1, 1) };
        Self { timebase, uid: unsafe { libc::getuid() }, details: Mutex::new(HashMap::new()) }
    }

    /// CPU times from libproc are in Mach absolute-time units, not nanoseconds.
    fn ticks_to_ns(&self, ticks: u64) -> u64 {
        (ticks as u128 * self.timebase.0 as u128 / self.timebase.1 as u128) as u64
    }

    fn list_pids(&self) -> Result<Vec<Pid>, TelemetryError> {
        let mut pids: Vec<pid_t> = vec![0; 4096];
        let bytes_returned = unsafe {
            proc_listpids(
                PROC_ALL_PIDS,
                0,
                pids.as_mut_ptr() as *mut c_void,
                (pids.len() * mem::size_of::<pid_t>()) as c_int,
            )
        };

        if bytes_returned <= 0 {
            return Err(TelemetryError::OsError(format!(
                "proc_listpids returned {}",
                bytes_returned
            )));
        }

        let count = (bytes_returned as usize) / mem::size_of::<pid_t>();
        pids.truncate(count);
        Ok(pids.into_iter().filter(|&p| p > 0).map(|p| p as Pid).collect())
    }

    fn fetch_process_snapshot(
        &self,
        pid: Pid,
        details: &mut HashMap<Pid, Details>,
        args_buf: &mut Vec<u8>,
    ) -> Option<ProcessSnapshot> {
        let pid_i32 = pid as pid_t;

        // 1. Fetch proc_bsdinfo
        let mut bsd_info: proc_bsdinfo = unsafe { mem::zeroed() };
        let bsd_res = unsafe {
            proc_pidinfo(
                pid_i32,
                PROC_PIDTBSDINFO,
                0,
                &mut bsd_info as *mut _ as *mut c_void,
                mem::size_of::<proc_bsdinfo>() as c_int,
            )
        };

        if bsd_res <= 0 {
            return None;
        }

        // Parse BSD Process Name
        let name_str = {
            let nul_pos = bsd_info.pbi_name.iter().position(|&c| c == 0).unwrap_or(bsd_info.pbi_name.len());
            let raw_str = String::from_utf8_lossy(&bsd_info.pbi_name[..nul_pos]).trim().to_string();
            if raw_str.is_empty() {
                let comm_nul = bsd_info.pbi_comm.iter().position(|&c| c == 0).unwrap_or(bsd_info.pbi_comm.len());
                let comm_str = String::from_utf8_lossy(&bsd_info.pbi_comm[..comm_nul]).trim().to_string();
                if comm_str.is_empty() {
                    format!("PID {}", pid)
                } else {
                    comm_str
                }
            } else {
                raw_str
            }
        };

        // 2. Fetch proc_taskinfo
        let mut task_info: proc_taskinfo = unsafe { mem::zeroed() };
        let _task_res = unsafe {
            proc_pidinfo(
                pid_i32,
                PROC_PIDTASKINFO,
                0,
                &mut task_info as *mut _ as *mut c_void,
                mem::size_of::<proc_taskinfo>() as c_int,
            )
        };

        // 3. Fetch executable path via proc_pidpath
        let mut path_buf = [0u8; 1024];
        let path_res = unsafe {
            proc_pidpath(
                pid_i32,
                path_buf.as_mut_ptr() as *mut c_void,
                path_buf.len() as u32,
            )
        };

        let exec_path = if path_res > 0 {
            CStr::from_bytes_until_nul(&path_buf)
                .ok()
                .map(|cs| PathBuf::from(cs.to_string_lossy().into_owned()))
        } else {
            None
        };

        // 4. Fetch rusage_info_v4 for physical memory footprint & I/O
        let mut rusage: rusage_info_v4 = unsafe { mem::zeroed() };
        let rusage_res = unsafe { proc_pid_rusage(pid_i32, RUSAGE_INFO_V4, &mut rusage) };

        let (phys_footprint, user_time_ns, system_time_ns, disk_read, disk_write) = if rusage_res == 0 {
            (
                rusage.ri_phys_footprint,
                self.ticks_to_ns(rusage.ri_user_time),
                self.ticks_to_ns(rusage.ri_system_time),
                rusage.ri_diskio_bytesread,
                rusage.ri_diskio_byteswritten,
            )
        } else {
            (
                task_info.pti_resident_size,
                self.ticks_to_ns(task_info.pti_total_user),
                self.ticks_to_ns(task_info.pti_total_system),
                0,
                0,
            )
        };

        let started_us = bsd_info.pbi_start_tvsec.saturating_mul(1_000_000).saturating_add(bsd_info.pbi_start_tvusec);
        let start_time = (bsd_info.pbi_start_tvsec > 0)
            .then(|| UNIX_EPOCH + Duration::from_micros(started_us));

        // Grouping uses these to recognise Claude Code, dev servers and MCP servers. Command
        // lines are only read for runtimes such as node, whose name alone says little.
        let runtime = is_runtime_process(&name_str, exec_path.as_deref());
        let (command_line, working_directory) = if self.wants_details(bsd_info.pbi_uid, exec_path.as_deref(), runtime) {
            let stale = details.get(&pid).is_none_or(|d| {
                d.started_us != started_us || d.name != name_str || d.exec_path.as_deref() != exec_path.as_deref()
            });
            if stale {
                let command_line = if runtime { read_args(pid, args_buf) } else { Vec::new() };
                details.insert(
                    pid,
                    Details {
                        started_us,
                        name: name_str.clone(),
                        exec_path: exec_path.clone(),
                        command_line,
                        working_directory: working_directory(pid),
                    },
                );
            }
            let d = &details[&pid];
            (d.command_line.clone(), d.working_directory.clone())
        } else {
            (Vec::new(), None)
        };

        let info = ProcessInfo {
            pid,
            ppid: bsd_info.pbi_ppid as Pid,
            name: name_str,
            executable_path: exec_path,
            command_line,
            working_directory,
            user_id: bsd_info.pbi_uid,
            start_time,
        };

        let metrics = ProcessMetrics {
            phys_footprint,
            rss: task_info.pti_resident_size,
            virtual_size: task_info.pti_virtual_size,
            compressed: 0,
            cpu_usage_pct: 0.0,
            user_time_ns,
            system_time_ns,
            disk_read_bytes: disk_read,
            disk_write_bytes: disk_write,
            thread_count: task_info.pti_threadnum as u32,
        };

        Some(ProcessSnapshot { info, metrics })
    }

    /// Our own processes outside an app bundle (helpers in a bundle are grouped by it), and
    /// runtimes anywhere: python.org's Python runs from inside `Python.app`.
    fn wants_details(&self, uid: u32, exec_path: Option<&Path>, runtime: bool) -> bool {
        uid == self.uid && exec_path.is_some_and(|p| runtime || !p.to_string_lossy().contains(".app/"))
    }
}

#[async_trait]
impl SystemCollector for MacOsCollector {
    async fn collect_system_metrics(&self) -> Result<SystemMetrics, TelemetryError> {
        let total_memory: u64 = sysctl_value(c"hw.memsize").unwrap_or(0);
        let page_size: u64 = sysctl_value::<u64>(c"hw.pagesize").unwrap_or(16384);

        let mut vm: libc::vm_statistics64 = unsafe { mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        #[allow(deprecated)]
        let kr = unsafe {
            libc::host_statistics64(
                libc::mach_host_self(),
                libc::HOST_VM_INFO64,
                &mut vm as *mut _ as libc::host_info64_t,
                &mut count,
            )
        };
        if kr != libc::KERN_SUCCESS {
            return Err(TelemetryError::OsError(format!("host_statistics64 returned {kr}")));
        }

        let swap: libc::xsw_usage = sysctl_value(c"vm.swapusage").unwrap_or(unsafe { mem::zeroed() });
        // kern.memorystatus_level is the share of memory still available to the system (0-100).
        let available_level: u32 = sysctl_value(c"kern.memorystatus_level").unwrap_or(100);

        let pages = |n: u64| n * page_size;
        Ok(SystemMetrics {
            total_memory,
            free_memory: pages(vm.free_count as u64),
            active_memory: pages(vm.active_count as u64),
            inactive_memory: pages(vm.inactive_count as u64),
            wired_memory: pages(vm.wire_count as u64),
            compressed_memory: pages(vm.compressor_page_count as u64),
            swap_used: swap.xsu_used,
            swap_total: swap.xsu_total,
            memory_pressure_pct: 100.0 - available_level.min(100) as f32,
            memory_stall_pct: None,
            global_cpu_pct: 0.0,
        })
    }

    async fn collect_processes(&self) -> Result<HashMap<Pid, ProcessSnapshot>, TelemetryError> {
        let pids = self.list_pids()?;
        let mut map = HashMap::new();
        let mut details = self
            .details
            .lock()
            .map_err(|_| TelemetryError::OsError("process details cache poisoned".into()))?;
        // Allocated on first use, so passes with no new processes allocate nothing.
        let mut args_buf = Vec::new();

        for pid in pids {
            if let Some(snap) = self.fetch_process_snapshot(pid, &mut details, &mut args_buf) {
                map.insert(pid, snap);
            }
        }
        details.retain(|pid, _| map.contains_key(pid));

        Ok(map)
    }
}

/// Reads a fixed-size value via `sysctlbyname`, or `None` if the call fails.
fn sysctl_value<T: Copy>(name: &std::ffi::CStr) -> Option<T> {
    let mut value: T = unsafe { mem::zeroed() };
    let mut size = mem::size_of::<T>();
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut value as *mut T as *mut c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && size == mem::size_of::<T>()).then_some(value)
}

/// The process's arguments via `KERN_PROCARGS2`, or nothing if macOS won't tell us.
fn read_args(pid: Pid, buf: &mut Vec<u8>) -> Vec<String> {
    if buf.is_empty() {
        let argmax: c_int = sysctl_value(c"kern.argmax").unwrap_or(1 << 20);
        buf.resize(argmax.max(4096) as usize, 0);
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as c_int];
    let mut size = buf.len();
    let rc = unsafe {
        libc::sysctl(mib.as_mut_ptr(), mib.len() as u32, buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0)
    };
    if rc != 0 {
        return Vec::new();
    }
    parse_procargs2(&buf[..size.min(buf.len())])
}

/// `KERN_PROCARGS2` layout: `argc` (i32), the executable path, NUL padding, then `argc`
/// NUL-terminated arguments followed by the environment, which we never read.
fn parse_procargs2(data: &[u8]) -> Vec<String> {
    const MAX_ARGS: usize = 4096;
    let Some((argc, rest)) = data.split_first_chunk::<4>() else {
        return Vec::new();
    };
    let argc = i32::from_ne_bytes(*argc).clamp(0, MAX_ARGS as i32) as usize;
    let after_exec = rest.iter().position(|&b| b == 0).map_or(&[][..], |end| &rest[end..]);
    let args_start = after_exec.iter().position(|&b| b != 0).unwrap_or(after_exec.len());
    after_exec[args_start..]
        .split(|&b| b == 0)
        .take(argc)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect()
}

/// The process's current working folder.
fn working_directory(pid: Pid) -> Option<PathBuf> {
    let mut info: proc_vnodepathinfo = unsafe { mem::zeroed() };
    let size = mem::size_of::<proc_vnodepathinfo>() as c_int;
    let written = unsafe {
        proc_pidinfo(pid as pid_t, PROC_PIDVNODEPATHINFO, 0, &mut info as *mut _ as *mut c_void, size)
    };
    if written != size {
        return None;
    }
    let path = CStr::from_bytes_until_nul(&info.pvi_cdir.vip_path).ok()?.to_string_lossy().into_owned();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn procargs2_skips_the_executable_path_and_environment() {
        let mut data = 2i32.to_ne_bytes().to_vec();
        data.extend_from_slice(b"/usr/local/bin/node\0\0\0\0node\0/work/shop/node_modules/.bin/next\0SECRET=1\0");
        assert_eq!(parse_procargs2(&data), ["node", "/work/shop/node_modules/.bin/next"]);
        assert!(parse_procargs2(&[1, 0]).is_empty());
        assert!(parse_procargs2(&(-3i32).to_ne_bytes()).is_empty());
    }

    #[test]
    fn reads_our_own_command_line_and_working_folder() {
        let me = std::process::id();
        let mut buf = Vec::new();
        let args = read_args(me, &mut buf);
        assert!(!args.is_empty(), "our own arguments are readable");
        assert_eq!(working_directory(me), std::env::current_dir().ok());
    }
}
