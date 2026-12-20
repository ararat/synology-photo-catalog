//! Zero-dependency Linux `/proc` system & process resource monitor.
//!
//! Samples this process's CPU %, RSS memory, peak RSS, NAS-wide CPU %,
//! NAS RAM usage, load average, and SQLite database/WAL file sizes so the
//! Synology Web UI can display live resource health without external crates.

use serde::Serialize;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::sync::Mutex;
#[cfg(target_os = "linux")]
use std::time::Instant;

/// Snapshot of live process, NAS host, and SQLite storage metrics.
#[derive(Debug, Clone, Serialize)]
pub struct SystemMetrics {
    pub platform: &'static str,
    pub cpu_cores: usize,
    /// This app process's CPU usage as a percentage of total NAS CPU capacity (0.0–100.0).
    pub app_cpu_pct: Option<f64>,
    /// NAS system-wide CPU usage percentage (0.0–100.0).
    pub system_cpu_pct: Option<f64>,
    /// This app process's current Resident Set Size (RAM) in bytes.
    pub app_rss_bytes: Option<u64>,
    /// This app process's peak Resident Set Size (VmHWM) in bytes.
    pub app_peak_rss_bytes: Option<u64>,
    /// Total NAS physical RAM in bytes.
    pub system_mem_total_bytes: Option<u64>,
    /// Used NAS RAM (`MemTotal - MemAvailable`) in bytes.
    pub system_mem_used_bytes: Option<u64>,
    /// Used NAS RAM percentage (0.0–100.0).
    pub system_mem_used_pct: Option<f64>,
    /// 1-minute Linux load average.
    pub load_avg_1m: Option<f64>,
    /// Main SQLite database file size in bytes.
    pub db_size_bytes: u64,
    /// SQLite Write-Ahead Log (`-wal`) file size in bytes.
    pub wal_size_bytes: u64,
    /// SQLite journal mode (always `"WAL"`).
    pub journal_mode: &'static str,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct CpuSampleState {
    last_instant: Option<Instant>,
    last_proc_ticks: Option<u64>,
    last_sys_busy: Option<u64>,
    last_sys_total: Option<u64>,
    last_app_cpu_pct: Option<f64>,
    last_sys_cpu_pct: Option<f64>,
}

/// Stateful sampler that tracks previous `/proc` CPU tick counters across polls.
pub struct SystemMetricsSampler {
    cpu_cores: usize,
    #[cfg(target_os = "linux")]
    clk_tck: f64,
    #[cfg(target_os = "linux")]
    state: Mutex<CpuSampleState>,
}

impl Default for SystemMetricsSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemMetricsSampler {
    pub fn new() -> Self {
        Self {
            cpu_cores: num_cpus::get().max(1),
            // Linux USER_HZ is 100 on x86_64 (including Synology DS418play apollolake).
            #[cfg(target_os = "linux")]
            clk_tck: 100.0,
            #[cfg(target_os = "linux")]
            state: Mutex::new(CpuSampleState::default()),
        }
    }

    /// Collect a fresh resource metrics snapshot. Pure in-memory + `/proc` reads (no SQLite queries).
    pub fn sample(&self, db_path: &Path) -> SystemMetrics {
        let db_size_bytes = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
        let wal_path = format!("{}-wal", db_path.display());
        let wal_size_bytes = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);

        #[cfg(target_os = "linux")]
        {
            let (app_rss_bytes, app_peak_rss_bytes) = std::fs::read_to_string("/proc/self/status")
                .ok()
                .map(|s| parse_proc_self_status(&s))
                .unwrap_or((None, None));

            let (system_mem_total_bytes, system_mem_used_bytes, system_mem_used_pct) =
                std::fs::read_to_string("/proc/meminfo")
                    .ok()
                    .map(|s| parse_proc_meminfo(&s))
                    .unwrap_or((None, None, None));

            let load_avg_1m = std::fs::read_to_string("/proc/loadavg")
                .ok()
                .and_then(|s| parse_loadavg(&s));

            let proc_ticks = std::fs::read_to_string("/proc/self/stat")
                .ok()
                .and_then(|s| parse_proc_self_stat_ticks(&s));

            let sys_ticks = std::fs::read_to_string("/proc/stat")
                .ok()
                .and_then(|s| parse_proc_stat_cpu(&s));

            let (app_cpu_pct, system_cpu_pct) = self.update_cpu_deltas(proc_ticks, sys_ticks);

            SystemMetrics {
                platform: "linux",
                cpu_cores: self.cpu_cores,
                app_cpu_pct,
                system_cpu_pct,
                app_rss_bytes,
                app_peak_rss_bytes,
                system_mem_total_bytes,
                system_mem_used_bytes,
                system_mem_used_pct,
                load_avg_1m,
                db_size_bytes,
                wal_size_bytes,
                journal_mode: "WAL",
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            SystemMetrics {
                platform: std::env::consts::OS,
                cpu_cores: self.cpu_cores,
                app_cpu_pct: None,
                system_cpu_pct: None,
                app_rss_bytes: None,
                app_peak_rss_bytes: None,
                system_mem_total_bytes: None,
                system_mem_used_bytes: None,
                system_mem_used_pct: None,
                load_avg_1m: None,
                db_size_bytes,
                wal_size_bytes,
                journal_mode: "WAL",
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn update_cpu_deltas(
        &self,
        proc_ticks: Option<u64>,
        sys_ticks: Option<(u64, u64)>,
    ) -> (Option<f64>, Option<f64>) {
        let mut st = self.state.lock().unwrap();
        let now = Instant::now();

        if let Some(prev_inst) = st.last_instant {
            let dt = now.duration_since(prev_inst).as_secs_f64();
            // Only recompute when at least 200ms has elapsed to avoid jitter
            if dt >= 0.2 {
                if let (Some(curr_p), Some(prev_p)) = (proc_ticks, st.last_proc_ticks) {
                    let delta_ticks = curr_p.saturating_sub(prev_p) as f64;
                    let cpu_secs = delta_ticks / self.clk_tck;
                    let pct = ((cpu_secs / (dt * self.cpu_cores as f64)) * 100.0).clamp(0.0, 100.0);
                    st.last_app_cpu_pct = Some((pct * 10.0).round() / 10.0);
                }
                if let (Some((curr_busy, curr_tot)), Some(prev_busy), Some(prev_tot)) =
                    (sys_ticks, st.last_sys_busy, st.last_sys_total)
                {
                    let d_tot = curr_tot.saturating_sub(prev_tot);
                    let d_busy = curr_busy.saturating_sub(prev_busy);
                    if d_tot > 0 {
                        let pct = ((d_busy as f64 / d_tot as f64) * 100.0).clamp(0.0, 100.0);
                        st.last_sys_cpu_pct = Some((pct * 10.0).round() / 10.0);
                    }
                }
                st.last_instant = Some(now);
                st.last_proc_ticks = proc_ticks;
                if let Some((b, t)) = sys_ticks {
                    st.last_sys_busy = Some(b);
                    st.last_sys_total = Some(t);
                }
            }
        } else {
            st.last_instant = Some(now);
            st.last_proc_ticks = proc_ticks;
            if let Some((b, t)) = sys_ticks {
                st.last_sys_busy = Some(b);
                st.last_sys_total = Some(t);
            }
        }

        (st.last_app_cpu_pct, st.last_sys_cpu_pct)
    }
}

/// Parse `VmRSS:` and `VmHWM:` from Linux `/proc/self/status` (values in kB -> bytes).
pub fn parse_proc_self_status(content: &str) -> (Option<u64>, Option<u64>) {
    let mut rss = None;
    let mut hwm = None;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss = parse_kb_field(rest);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm = parse_kb_field(rest);
        }
    }
    (rss, hwm)
}

/// Parse `MemTotal:` and `MemAvailable:` from Linux `/proc/meminfo`.
pub fn parse_proc_meminfo(content: &str) -> (Option<u64>, Option<u64>, Option<f64>) {
    let mut total = None;
    let mut available = None;
    let mut free = None;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = parse_kb_field(rest);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available = parse_kb_field(rest);
        } else if let Some(rest) = line.strip_prefix("MemFree:") {
            free = parse_kb_field(rest);
        }
    }
    if let Some(t) = total {
        let avail = available.or(free).unwrap_or(0);
        let used = t.saturating_sub(avail);
        let pct = if t > 0 {
            Some(((used as f64 / t as f64) * 1000.0).round() / 10.0)
        } else {
            None
        };
        (Some(t), Some(used), pct)
    } else {
        (None, None, None)
    }
}

/// Parse 1-minute load average from `/proc/loadavg`.
pub fn parse_loadavg(content: &str) -> Option<f64> {
    content.split_whitespace().next()?.parse::<f64>().ok()
}

/// Parse `utime + stime` ticks from `/proc/self/stat`.
/// Safely skips the `(comm)` field even if the process name contains spaces or parentheses.
pub fn parse_proc_self_stat_ticks(content: &str) -> Option<u64> {
    let rparen = content.rfind(')')?;
    let after = content.get(rparen + 1..)?.trim();
    let fields: Vec<&str> = after.split_whitespace().collect();
    // After ')': field 0 is state (3rd overall), field 11 is utime (14th), field 12 is stime (15th)
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime.saturating_add(stime))
}

/// Parse aggregate `(busy_ticks, total_ticks)` from the first `cpu ` line of `/proc/stat`.
pub fn parse_proc_stat_cpu(content: &str) -> Option<(u64, u64)> {
    let cpu_line = content.lines().find(|l| l.starts_with("cpu "))?;
    let nums: Vec<u64> = cpu_line
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    if nums.len() < 4 {
        return None;
    }
    let idle = nums[3].saturating_add(*nums.get(4).unwrap_or(&0)); // idle + iowait
    let total: u64 = nums.iter().copied().sum();
    let busy = total.saturating_sub(idle);
    Some((busy, total))
}

fn parse_kb_field(s: &str) -> Option<u64> {
    let kb: u64 = s.split_whitespace().next()?.parse().ok()?;
    Some(kb.saturating_mul(1024))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_proc_self_status() {
        let sample = "Name:\tsynology-photo-c\nVmPeak:\t  204800 kB\nVmHWM:\t   65536 kB\nVmRSS:\t   49152 kB\n";
        let (rss, hwm) = parse_proc_self_status(sample);
        assert_eq!(rss, Some(49152 * 1024));
        assert_eq!(hwm, Some(65536 * 1024));
    }

    #[test]
    fn test_parse_proc_meminfo() {
        let sample = "MemTotal:        2048000 kB\nMemFree:          100000 kB\nMemAvailable:     512000 kB\n";
        let (total, used, pct) = parse_proc_meminfo(sample);
        assert_eq!(total, Some(2048000 * 1024));
        assert_eq!(used, Some(1536000 * 1024));
        assert_eq!(pct, Some(75.0));
    }

    #[test]
    fn test_parse_proc_self_stat_ticks() {
        let sample = "1234 (photo (catalog)) S 1 1234 1234 0 -1 4194304 100 0 0 0 250 50 0 0 20 0 4 0 1000";
        assert_eq!(parse_proc_self_stat_ticks(sample), Some(300));
    }

    #[test]
    fn test_parse_proc_stat_cpu() {
        let sample = "cpu  100 20 80 700 100 0 0 0 0 0\ncpu0 50 10 40 350 50 0 0 0 0 0\n";
        let (busy, total) = parse_proc_stat_cpu(sample).unwrap();
        assert_eq!(total, 1000);
        assert_eq!(busy, 200);
    }

    #[test]
    fn test_parse_loadavg() {
        assert_eq!(parse_loadavg("1.42 1.18 0.95 2/245 9876\n"), Some(1.42));
    }
}
