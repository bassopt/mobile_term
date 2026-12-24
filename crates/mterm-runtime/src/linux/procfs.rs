//! The parts of `/proc` that shells, `ps` and `htop` read.

use super::fd::DirEntry;
use super::{Kernel, Proc, State};

pub enum Node {
    File(Vec<u8>),
    Dir(Vec<DirEntry>),
    Link(String),
}

pub fn ino(path: &str) -> u64 {
    path.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

fn dir(names: impl IntoIterator<Item = (String, u8)>) -> Node {
    let dots = [(".".to_string(), 4), ("..".to_string(), 4)];
    Node::Dir(
        dots.into_iter()
            .chain(names)
            .map(|(name, kind)| DirEntry { ino: ino(&name), name, kind })
            .collect(),
    )
}

fn state_char(p: &Proc, current: bool) -> char {
    match p.state {
        _ if current => 'R',
        State::Ready => 'R',
        State::Blocked => 'S',
        State::Stopped => 'T',
        State::Zombie(_) => 'Z',
    }
}

fn comm(p: &Proc) -> String {
    let base = p.exe.rsplit('/').next().unwrap_or("?");
    base.chars().take(15).collect()
}

fn process(k: &Kernel, p: &Proc, rest: &str, current: bool) -> Option<Node> {
    let ram = p.cpu.mem.resident_bytes();
    let pages = ram / 4096;
    Some(match rest {
        "" => dir(["stat", "statm", "status", "cmdline", "comm", "environ", "maps", "io"]
            .map(|n| (n.to_string(), 8))
            .into_iter()
            .chain([("exe".into(), 10), ("cwd".into(), 10), ("root".into(), 10), ("fd".into(), 4), ("task".into(), 4)])),
        "exe" => Node::Link(p.exe.clone()),
        "cwd" => Node::Link(p.cwd.clone()),
        "root" => Node::Link("/".into()),
        "fd" => dir(p.fds.keys().map(|n| (n.to_string(), 10))),
        "task" => dir([(p.pid.to_string(), 4)]),
        "comm" => Node::File(format!("{}\n", comm(p)).into_bytes()),
        "cmdline" => Node::File(p.argv.iter().flat_map(|a| a.bytes().chain([0])).collect()),
        "environ" | "maps" | "io" => Node::File(Vec::new()),
        "statm" => Node::File(format!("{pages} {pages} 0 0 0 {pages} 0\n").into_bytes()),
        "stat" => Node::File(
            format!(
                "{} ({}) {} {} {} {} 34816 {} 0 0 0 0 0 {} 0 0 0 20 0 1 0 {} {} {} 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
                p.pid,
                comm(p),
                state_char(p, current),
                p.ppid,
                p.pgid,
                p.sid,
                k.tty.fg_pgrp,
                p.ticks / 1_000_000,
                p.started,
                ram,
                pages,
            )
            .into_bytes(),
        ),
        "status" => Node::File(
            format!(
                "Name:\t{}\nState:\t{}\nTgid:\t{}\nPid:\t{}\nPPid:\t{}\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nVmSize:\t{} kB\nVmRSS:\t{} kB\nThreads:\t1\n",
                comm(p),
                state_char(p, current),
                p.pid,
                p.pid,
                p.ppid,
                ram / 1024,
                ram / 1024,
            )
            .into_bytes(),
        ),
        r => {
            if let Some(n) = r.strip_prefix("fd/").and_then(|n| n.parse::<i32>().ok()) {
                let f = &p.fds.get(&n)?.file;
                return Some(Node::Link(if f.path.is_empty() { format!("pipe:[{n}]") } else { f.path.clone() }));
            }
            let tid = r.strip_prefix("task/")?;
            let (tid, rest) = tid.split_once('/').unwrap_or((tid, ""));
            if tid.parse::<i32>().ok()? != p.pid {
                return None;
            }
            return process(k, p, rest, current);
        }
    })
}

/// The generated node at guest `path`, if `/proc` provides one.
pub fn lookup(k: &Kernel, current: &Proc, path: &str) -> Option<Node> {
    if path != "/proc" && !path.starts_with("/proc/") {
        return None;
    }
    let rest = path["/proc".len()..].trim_start_matches('/');
    let uptime = k.boot.elapsed().as_secs_f64() + 60.0;
    let text = |s: String| Some(Node::File(s.into_bytes()));
    let count = k.procs.len() + 1;
    match rest {
        "" => {
            let mut pids: Vec<i32> = k.procs.keys().copied().chain([current.pid]).collect();
            pids.sort();
            let files = ["cpuinfo", "filesystems", "loadavg", "meminfo", "mounts", "stat", "uptime", "version"];
            Some(dir(pids
                .into_iter()
                .map(|p| (p.to_string(), 4))
                .chain([("self".to_string(), 10)])
                .chain(files.map(|f| (f.to_string(), 8)))))
        }
        "self" => Some(Node::Link(current.pid.to_string())),
        "uptime" => text(format!("{uptime:.2} {uptime:.2}\n")),
        "loadavg" => text(format!("0.00 0.00 0.00 1/{count} {}\n", k.next_pid - 1)),
        "stat" => {
            let ticks = (uptime * 100.0) as u64;
            let busy = k.instructions / 1_000_000;
            let idle = ticks.saturating_sub(busy);
            let boot = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
                .saturating_sub(uptime as u64);
            text(format!(
                "cpu  {busy} 0 0 {idle} 0 0 0 0 0 0\ncpu0 {busy} 0 0 {idle} 0 0 0 0 0 0\nintr 0\nctxt 0\nbtime {boot}\nprocesses {}\nprocs_running 1\nprocs_blocked 0\n",
                k.next_pid - 1000
            ))
        }
        "mounts" => text("/dev/root / ext4 rw,relatime 0 0\nproc /proc proc rw 0 0\n".into()),
        "filesystems" => text("nodev\tproc\n\text4\n".into()),
        "meminfo" => {
            let used: u64 = k.procs.values().map(|p| p.cpu.mem.resident_bytes()).sum::<u64>()
                + current.cpu.mem.resident_bytes();
            let total = 4u64 << 20;
            let free = total.saturating_sub(used / 1024);
            text(format!("MemTotal: {total} kB\nMemFree: {free} kB\nMemAvailable: {free} kB\nBuffers: 0 kB\nCached: 0 kB\nSwapCached: 0 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\nShmem: 0 kB\nSReclaimable: 0 kB\n"))
        }
        r => {
            let (pid, rest) = r.split_once('/').unwrap_or((r, ""));
            let pid: i32 = pid.parse().ok()?;
            if pid == current.pid {
                process(k, current, rest, true)
            } else {
                process(k, k.procs.get(&pid)?, rest, false)
            }
        }
    }
}
