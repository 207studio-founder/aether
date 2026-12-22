use crate::types::Usage;
use std::time::Instant;

#[derive(Debug, Clone, Copy)]
pub struct ModelPricing {
    pub input_per_mtok_usd: f64,
    pub output_per_mtok_usd: f64,
    pub cache_read_per_mtok_usd: f64,
    pub cache_write_per_mtok_usd: f64,
}

impl Default for ModelPricing {
    fn default() -> Self {
        Self {
            input_per_mtok_usd: 3.0,
            output_per_mtok_usd: 15.0,
            cache_read_per_mtok_usd: 0.30,
            cache_write_per_mtok_usd: 3.75,
        }
    }
}

pub struct Meter {
    started_at: Instant,
    pub turns: u64,
    pub active_context_tokens: u64,
    pub cumulative: Usage,
    pub pricing: ModelPricing,
}

impl Default for Meter {
    fn default() -> Self {
        Self::new(ModelPricing::default())
    }
}

impl Meter {
    pub fn new(pricing: ModelPricing) -> Self {
        Self {
            started_at: Instant::now(),
            turns: 0,
            active_context_tokens: 0,
            cumulative: Usage::default(),
            pricing,
        }
    }

    pub fn record_turn(&mut self, active_context_tokens: u64, turn_usage: Usage) {
        self.turns += 1;
        self.active_context_tokens = active_context_tokens;
        self.cumulative.add_assign(turn_usage);
    }

    pub fn cache_hit_ratio(&self) -> f64 {
        let total_input = self.cumulative.input_tokens + self.cumulative.cache_read_tokens;
        if total_input == 0 {
            return 0.0;
        }
        self.cumulative.cache_read_tokens as f64 / total_input as f64
    }

    pub fn estimated_cost_usd(&self) -> f64 {
        let u = self.cumulative;
        (u.input_tokens as f64 * self.pricing.input_per_mtok_usd
            + u.output_tokens as f64 * self.pricing.output_per_mtok_usd
            + u.cache_read_tokens as f64 * self.pricing.cache_read_per_mtok_usd
            + u.cache_write_tokens as f64 * self.pricing.cache_write_per_mtok_usd)
            / 1_000_000.0
    }

    pub fn elapsed_secs(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64()
    }

    pub fn format_line(&self) -> String {
        let ctx_k = self.active_context_tokens as f64 / 1000.0;
        let cache_pct = (self.cache_hit_ratio() * 100.0).round() as u64;
        let cost = self.estimated_cost_usd();
        let rss_mb = current_rss_bytes() as f64 / (1024.0 * 1024.0);
        let wall = self.elapsed_secs();
        format!(
            "[turn={} ctx={:.1}k cache={}% cost=${:.4} rss={:.1}MB wall={:.2}s]",
            self.turns, ctx_k, cache_pct, cost, rss_mb, wall
        )
    }
}

#[cfg(unix)]
pub fn current_rss_bytes() -> u64 {
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) == 0 {
            #[cfg(target_os = "macos")]
            {
                return usage.ru_maxrss as u64;
            }
            #[cfg(not(target_os = "macos"))]
            {
                return (usage.ru_maxrss as u64).saturating_mul(1024);
            }
        }
    }
    0
}

#[cfg(windows)]
#[repr(C)]
struct ProcessMemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> *mut core::ffi::c_void;
    fn K32GetProcessMemoryInfo(
        process: *mut core::ffi::c_void,
        counters: *mut ProcessMemoryCounters,
        cb: u32,
    ) -> i32;
}

#[cfg(windows)]
pub fn current_rss_bytes() -> u64 {
    unsafe {
        let mut counters: ProcessMemoryCounters = std::mem::zeroed();
        let cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        counters.cb = cb;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, cb) != 0 {
            return counters.peak_working_set_size as u64;
        }
    }
    0
}

#[cfg(not(any(unix, windows)))]
pub fn current_rss_bytes() -> u64 {
    0
}

#[cfg(target_os = "linux")]
pub fn current_live_rss_bytes() -> u64 {
    if let Ok(raw) = std::fs::read_to_string("/proc/self/smaps_rollup") {
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("Pss:") {
                if let Some(kb) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                    return kb.saturating_mul(1024);
                }
            }
        }
    }
    if let Ok(raw) = std::fs::read_to_string("/proc/self/status") {
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(kb) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                    return kb.saturating_mul(1024);
                }
            }
        }
    }
    current_rss_bytes()
}

#[cfg(target_os = "macos")]
pub fn current_live_rss_bytes() -> u64 {
    let pid = std::process::id().to_string();
    if let Ok(out) = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
    {
        if out.status.success() {
            if let Ok(kb) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>() {
                return kb.saturating_mul(1024);
            }
        }
    }
    current_rss_bytes()
}

#[cfg(windows)]
pub fn current_live_rss_bytes() -> u64 {
    unsafe {
        let mut counters: ProcessMemoryCounters = std::mem::zeroed();
        let cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        counters.cb = cb;
        if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, cb) != 0 {
            return counters.working_set_size as u64;
        }
    }
    current_rss_bytes()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn current_live_rss_bytes() -> u64 {
    current_rss_bytes()
}
