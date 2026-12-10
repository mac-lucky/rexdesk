//! CPU time of this process and of Rex's own processes, so a bench can say what
//! drawing frames cost the terminal, not only rexdesk.

use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Proc {
    pub label: &'static str,
    pub pid: i32,
}

/// The Rex app and every Rex server process of this user. Their CPU is read
/// through proc_pidinfo, which works for processes of the same user.
pub fn rex_processes() -> Vec<Proc> {
    let mut pids = vec![0i32; 8192];
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as libc::c_int) };
    if n <= 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for &pid in &pids[..n as usize] {
        let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
        if len <= 0 {
            continue;
        }
        let path = String::from_utf8_lossy(&path[..len as usize]);
        if path.ends_with("/Rex.app/Contents/MacOS/Rex") {
            out.push(Proc { label: "rex-app", pid });
        } else if path.ends_with("/Rex Server.app/Contents/MacOS/rex") {
            out.push(Proc { label: "rex-server", pid });
        }
    }
    out
}

/// Total user + system CPU time of `pid`, or None when it can't be read.
pub fn cpu_time(pid: i32) -> Option<Duration> {
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, (&mut info as *mut libc::proc_taskinfo).cast(), size) };
    if n != size {
        return None;
    }
    // In Mach time units, which are not nanoseconds on Apple silicon.
    let ticks = info.pti_total_user + info.pti_total_system;
    let (numer, denom) = timebase();
    Some(Duration::from_nanos((ticks as u128 * numer as u128 / denom as u128) as u64))
}

#[allow(deprecated)]
fn timebase() -> (u32, u32) {
    let mut tb = libc::mach_timebase_info { numer: 0, denom: 0 };
    unsafe { libc::mach_timebase_info(&mut tb) };
    if tb.denom == 0 { (1, 1) } else { (tb.numer, tb.denom) }
}

pub fn self_cpu_time() -> Duration {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let tv = |t: libc::timeval| Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64);
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// CPU use over an interval, in percent of one core, per labelled process.
pub struct Meter {
    start: Instant,
    procs: Vec<(Proc, Option<Duration>)>,
    own: Duration,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Usage {
    pub label: String,
    pub pid: i32,
    pub percent: f64,
}

impl Meter {
    pub fn start(procs: &[Proc]) -> Meter {
        Meter { start: Instant::now(), procs: procs.iter().map(|p| (p.clone(), cpu_time(p.pid))).collect(), own: self_cpu_time() }
    }

    pub fn stop(&self) -> Vec<Usage> {
        let wall = self.start.elapsed().as_secs_f64().max(1e-6);
        let pct = |d: Duration| (d.as_secs_f64() / wall * 1000.0).round() / 10.0;
        let mut out = vec![Usage { label: "rexdesk".into(), pid: std::process::id() as i32, percent: pct(self_cpu_time() - self.own) }];
        for (p, before) in &self.procs {
            if let (Some(b), Some(a)) = (before, cpu_time(p.pid)) {
                out.push(Usage { label: p.label.into(), pid: p.pid, percent: pct(a.saturating_sub(*b)) });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_own_cpu_time() {
        let pid = std::process::id() as i32;
        let a = super::cpu_time(pid).expect("own task info");
        let mut x = 0u64;
        for i in 0..20_000_000u64 {
            x = x.wrapping_mul(31).wrapping_add(i);
        }
        std::hint::black_box(x);
        assert!(super::cpu_time(pid).unwrap() > a);
    }
}
