// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Heitor Faria

//! Memory guard for leaking service webviews.
//!
//! Some services (WhatsApp Web above all, Gmail to a lesser degree) leak
//! inside their web process: after a day or two a single WebKitWebProcess
//! holds several GB, mostly pushed to swap, and the whole desktop crawls.
//! Hibernation is opt-in and idle-based, so it never catches a leak in a
//! service the user keeps around.
//!
//! The guard runs every [`SWEEP_INTERVAL`]: it lists our WebKitWebProcess
//! children from `/proc`, attributes each new one to the service whose
//! webview was created or reloaded just before the process started, and
//! recycles (terminate + reload) a hidden service whose process exceeds
//! [`PROCESS_LIMIT_BYTES`], at most once per [`RECYCLE_COOLDOWN`], or per
//! [`HUGE_RECYCLE_COOLDOWN`] once past [`HUGE_PROCESS_BYTES`]: a service can
//! regain several GB within minutes of a reload. The visible
//! service is left alone unless it passes [`VISIBLE_LIMIT_BYTES`] while the
//! window has been out of focus for [`BLUR_BEFORE_VISIBLE_RECYCLE`], so a view
//! left open for days cannot leak forever. A process WebKit spawns later on
//! its own (e.g. a process swap on navigation) has no spawn mark; it is attributed through
//! the `sessions/<id>` cache it maps when that shows up, and otherwise only
//! logged once when over the limit. A hidden service whose process is older
//! than [`MAX_PROCESS_AGE`] is recycled too, whatever its size.
//!
//! Size includes GTT: GPU buffers in host RAM, a large share of a leaking
//! process that neither VmRSS nor VmSwap report.

use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};

use crate::commands::AppState;

/// Resident + swapped + GTT size above which a hidden service is recycled.
/// Gmail alone sits around 1.2 GB right after loading, so stay above that.
pub const PROCESS_LIMIT_BYTES: u64 = 1536 * 1024 * 1024;

/// Size above which even the visible service is recycled, once unfocused.
pub const VISIBLE_LIMIT_BYTES: u64 = HUGE_PROCESS_BYTES;

/// How long the window must be out of focus before recycling the visible service.
const BLUR_BEFORE_VISIBLE_RECYCLE: Duration = Duration::from_secs(10 * 60);

/// Minimum time between two recycles of the same service.
const RECYCLE_COOLDOWN: Duration = Duration::from_secs(6 * 60 * 60);

/// Well above any freshly loaded service: past this size the process regrew
/// since its last recycle, and waiting [`RECYCLE_COOLDOWN`] starves the host.
const HUGE_PROCESS_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Minimum time between two recycles of a service past [`HUGE_PROCESS_BYTES`].
const HUGE_RECYCLE_COOLDOWN: Duration = Duration::from_secs(30 * 60);

/// A service must have been hidden at least this long before a recycle.
const IDLE_BEFORE_RECYCLE: Duration = Duration::from_secs(5 * 60);

/// A web process this old is recycled even under the limit, once hidden for
/// [`IDLE_BEFORE_AGE_RECYCLE`], so a slow leak never gets to build up.
const MAX_PROCESS_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Hidden time required before an age-based recycle.
const IDLE_BEFORE_AGE_RECYCLE: Duration = Duration::from_secs(60 * 60);

/// Max delay between a webview spawn mark and its process start.
const SPAWN_WINDOW_SECS: f64 = 20.0;

/// How often the guard runs.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Linux exposes process start times in USER_HZ ticks, fixed at 100.
const CLOCK_TICKS_PER_SEC: f64 = 100.0;

/// One WebKitWebProcess child of this app.
#[derive(Debug, Clone, PartialEq)]
pub struct WebProcess {
    pub pid: u32,
    /// Start time in seconds since boot.
    pub started_at: f64,
    /// VmRSS + VmSwap + GTT in bytes.
    pub bytes: u64,
}

/// Record that `label` is about to spawn a web process (creation or reload).
pub fn note_spawn(state: &AppState, label: &str) {
    if let Some(now) = uptime_secs() {
        state.spawn_marks.lock().unwrap().push((label.to_string(), now));
    }
}

/// Record a focus change of the main window.
pub fn note_window_focus(state: &AppState, focused: bool) {
    *state.window_blurred_at.lock().unwrap() = (!focused).then(Instant::now);
}

/// Spawn the background memory guard.
pub fn start_memory_guard(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_INTERVAL);
        loop {
            tick.tick().await;
            sweep_leaking_services(&app);
        }
    });
}

fn sweep_leaking_services(app: &AppHandle) {
    let state: tauri::State<'_, AppState> = app.state();
    let procs = child_web_processes(std::process::id());
    let uptime = uptime_secs().unwrap_or(0.0);
    attribute_new_processes(&state, &procs, uptime);
    adopt_by_session(&state, &procs);
    report_unattributed(&state, &procs);
    let now = Instant::now();
    let Some((label, proc)) = pick_recycle_target(&state, &procs, now, uptime) else {
        return;
    };
    let Some(wv) = app.get_webview(&label) else { return };
    if has_live_audio(proc.pid) {
        eprintln!("[memguard] {label} has a live audio stream; recycle postponed");
        // Start the cooldown anyway, so the next sweep can pick another service.
        state.recycled_at.lock().unwrap().insert(label, now);
        return;
    }
    eprintln!(
        "[memguard] recycling {label}: web process at {} MB, {} h old",
        proc.bytes / (1024 * 1024),
        ((uptime - proc.started_at) / 3600.0) as u64,
    );
    state.web_pids.lock().unwrap().remove(&label);
    state.recycled_at.lock().unwrap().insert(label.clone(), now);
    if crate::hibernate::terminate_web_process(&wv) {
        note_spawn(&state, &label);
        crate::hibernate::reload_webview(&wv);
    }
}

/// Bind unattributed processes to the closest earlier spawn mark.
fn attribute_new_processes(state: &AppState, procs: &[WebProcess], now: f64) {
    let mut pids = state.web_pids.lock().unwrap();
    let mut marks = state.spawn_marks.lock().unwrap();
    pids.retain(|_, pid| procs.iter().any(|p| p.pid == *pid));
    let mut fresh: Vec<&WebProcess> =
        procs.iter().filter(|p| !pids.values().any(|pid| *pid == p.pid)).collect();
    fresh.sort_by(|a, b| a.started_at.total_cmp(&b.started_at));
    for proc in fresh {
        if let Some(idx) = closest_mark(&marks, proc.started_at) {
            let (label, _) = marks.remove(idx);
            pids.insert(label, proc.pid);
        }
    }
    marks.retain(|(_, t)| now - t <= SPAWN_WINDOW_SECS);
}

/// PIDs over the limit that no service owns yet.
fn unattributed_over_limit(state: &AppState, procs: &[WebProcess]) -> Vec<u32> {
    let pids = state.web_pids.lock().unwrap();
    procs
        .iter()
        .filter(|p| p.bytes > PROCESS_LIMIT_BYTES && !pids.values().any(|pid| *pid == p.pid))
        .map(|p| p.pid)
        .collect()
}

/// Attribute every process whose maps currently show a `sessions/<id>` path.
/// That path only shows up now and then (WebKit maps and unmaps cache files),
/// so every sweep looks, and a hit overrides a spawn-mark guess, which goes
/// wrong when several services start within the same second.
fn adopt_by_session(state: &AppState, procs: &[WebProcess]) {
    for proc in procs {
        let Ok(maps) = std::fs::read_to_string(format!("/proc/{}/maps", proc.pid)) else {
            continue;
        };
        if let Some(id) = session_id_from_maps(&maps) {
            adopt_process(&mut state.web_pids.lock().unwrap(), format!("svc-{id}"), proc, procs);
        }
    }
}

/// Bind `label` to `proc` unless a larger live process already owns it. WebKit
/// keeps the small process a service left behind on a process swap, and it maps
/// the same session, so the last hit must not win over the real one.
fn adopt_process(
    pids: &mut std::collections::HashMap<String, u32>,
    label: String,
    proc: &WebProcess,
    procs: &[WebProcess],
) {
    let owner = pids.get(&label).and_then(|pid| procs.iter().find(|p| p.pid == *pid));
    if owner.is_none_or(|o| o.bytes < proc.bytes) {
        bind_pid(pids, label, proc.pid);
    }
}

/// Bind `label` to `pid`, dropping any other label that claimed `pid`.
fn bind_pid(pids: &mut std::collections::HashMap<String, u32>, label: String, pid: u32) {
    pids.retain(|l, p| *p != pid || *l == label);
    pids.insert(label, pid);
}

/// First `…/sessions/<id>/…` service id mentioned in a maps body.
fn session_id_from_maps(maps: &str) -> Option<&str> {
    let rest = &maps[maps.find("/sessions/")? + "/sessions/".len()..];
    let id = &rest[..rest.find(['/', '\n'])?];
    (!id.is_empty()).then_some(id)
}

/// Log, once per PID, processes over the limit that stay unattributed.
fn report_unattributed(state: &AppState, procs: &[WebProcess]) {
    let mut reported = state.reported_pids.lock().unwrap();
    reported.retain(|pid| procs.iter().any(|p| p.pid == *pid));
    for pid in unattributed_over_limit(state, procs) {
        if reported.insert(pid) {
            let mb = procs.iter().find(|p| p.pid == pid).map_or(0, |p| p.bytes / (1024 * 1024));
            eprintln!("[memguard] unattributed web process {pid} at {mb} MB (not recycled)");
        }
    }
}

/// Index of the latest mark at or before `started_at` within the window.
/// One tick of slack covers the coarse process start clock.
fn closest_mark(marks: &[(String, f64)], started_at: f64) -> Option<usize> {
    let slack = 1.0 / CLOCK_TICKS_PER_SEC;
    marks
        .iter()
        .enumerate()
        .filter(|(_, (_, t))| *t <= started_at + slack && started_at - t <= SPAWN_WINDOW_SECS)
        .max_by(|a, b| a.1 .1.total_cmp(&b.1 .1))
        .map(|(i, _)| i)
}

/// The largest attributed service due for a recycle (`uptime` in seconds):
/// see [`needs_recycle`] for hidden ones, [`visible_needs_recycle`] for the
/// active one.
fn pick_recycle_target(
    state: &AppState,
    procs: &[WebProcess],
    now: Instant,
    uptime: f64,
) -> Option<(String, WebProcess)> {
    let active = state.active_view.lock().unwrap().clone();
    let blurred = state.window_blurred_at.lock().unwrap().map(|t| now.duration_since(t));
    let hibernated = state.hibernated.lock().unwrap();
    let last_used = state.last_used.lock().unwrap();
    let recycled_at = state.recycled_at.lock().unwrap();
    let pids = state.web_pids.lock().unwrap();
    let idle_for = |l: &str| last_used.get(l).map_or(Duration::MAX, |t| now.duration_since(*t));
    let cooled = |l: &str, bytes: u64| {
        recycled_at.get(l).is_none_or(|t| now.duration_since(*t) >= cooldown_for(bytes))
    };
    pids.iter()
        .filter(|(l, _)| !hibernated.contains(*l))
        .filter_map(|(l, pid)| procs.iter().find(|p| p.pid == *pid).map(|p| (l.clone(), p.clone())))
        .filter(|(l, p)| cooled(l, p.bytes))
        .filter(|(l, p)| {
            if active.as_deref() == Some(l.as_str()) {
                visible_needs_recycle(p, blurred)
            } else {
                needs_recycle(p, idle_for(l), uptime)
            }
        })
        .max_by_key(|(_, p)| p.bytes)
}

/// Cooldown that applies to a process of `bytes`.
fn cooldown_for(bytes: u64) -> Duration {
    if bytes > HUGE_PROCESS_BYTES {
        HUGE_RECYCLE_COOLDOWN
    } else {
        RECYCLE_COOLDOWN
    }
}

/// Over the limit and hidden a few minutes, or simply old and hidden a while:
/// webview leaks are cumulative, so a periodic reload resets them early.
fn needs_recycle(proc: &WebProcess, idle: Duration, uptime: f64) -> bool {
    let age = Duration::from_secs_f64((uptime - proc.started_at).max(0.0));
    (proc.bytes > PROCESS_LIMIT_BYTES && idle >= IDLE_BEFORE_RECYCLE)
        || (age >= MAX_PROCESS_AGE && idle >= IDLE_BEFORE_AGE_RECYCLE)
}

/// Very large while the user has been away from the window for a while.
fn visible_needs_recycle(proc: &WebProcess, blurred: Option<Duration>) -> bool {
    proc.bytes > VISIBLE_LIMIT_BYTES && blurred.is_some_and(|b| b >= BLUR_BEFORE_VISIBLE_RECYCLE)
}

/// Whether `pid` plays or records audio right now (a call, media). WebKit's own
/// `is_playing_audio` is useless here: it stays true for as long as WhatsApp
/// keeps an idle AudioContext. The sound server knows a paused (corked) stream.
/// `timeout` keeps a stuck sound server from blocking the guard; with no answer
/// the recycle goes ahead, since a leak left alone freezes the whole desktop.
fn has_live_audio(pid: u32) -> bool {
    ["sink-inputs", "source-outputs"].iter().any(|kind| {
        std::process::Command::new("timeout")
            .args(["5", "pactl", "list", kind])
            .env("LC_ALL", "C")
            .output()
            .is_ok_and(|out| has_uncorked_stream(&String::from_utf8_lossy(&out.stdout), pid))
    })
}

/// Whether a `pactl list` body shows a stream of `pid` that is not corked.
fn has_uncorked_stream(listing: &str, pid: u32) -> bool {
    let owner = format!("application.process.id = \"{pid}\"");
    listing.split("\n\n").any(|stream| {
        stream.lines().any(|l| l.trim() == owner)
            && stream.lines().any(|l| l.trim() == "Corked: no")
    })
}

/// WebKitWebProcess children of `parent`, read from `/proc`.
fn child_web_processes(parent: u32) -> Vec<WebProcess> {
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| read_web_process(pid, parent))
        .collect()
}

fn read_web_process(pid: u32, parent: u32) -> Option<WebProcess> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (comm, ppid, start_ticks) = parse_stat(&stat)?;
    if ppid != parent || !comm.starts_with("WebKitWebProces") {
        return None;
    }
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    Some(WebProcess {
        pid,
        started_at: start_ticks as f64 / CLOCK_TICKS_PER_SEC,
        bytes: parse_status_bytes(&status) + gpu_gtt_bytes(pid),
    })
}

/// `(comm, ppid, starttime)` from a `/proc/<pid>/stat` line.
fn parse_stat(stat: &str) -> Option<(String, u32, u64)> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat.get(open + 1..close)?.to_string();
    let fields: Vec<&str> = stat.get(close + 2..)?.split_whitespace().collect();
    // After "(comm) ": state=0, ppid=1, …, starttime=19 (field 22 overall).
    Some((comm, fields.get(1)?.parse().ok()?, fields.get(19)?.parse().ok()?))
}

/// VmRSS + VmSwap of a `/proc/<pid>/status` body, in bytes.
fn parse_status_bytes(status: &str) -> u64 {
    let kb = |key: &str| -> u64 {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.split_whitespace().next()?.parse().ok())
            .unwrap_or(0)
    };
    (kb("VmRSS:") + kb("VmSwap:")) * 1024
}

/// Host RAM `pid` holds as GPU buffers. One DRM client shows up on several file
/// descriptors, so each client id counts once.
fn gpu_gtt_bytes(pid: u32) -> u64 {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fdinfo")) else { return 0 };
    let mut clients = std::collections::HashMap::new();
    for fd in fds.flatten() {
        let Ok(body) = std::fs::read_to_string(fd.path()) else { continue };
        if let Some((client, bytes)) = parse_gtt_fdinfo(&body) {
            clients.insert(client, bytes);
        }
    }
    clients.values().sum()
}

/// `(client id, resident GTT bytes)` of an fdinfo body, when it is a DRM client.
fn parse_gtt_fdinfo(body: &str) -> Option<(u64, u64)> {
    Some((fdinfo_value(body, "drm-client-id:")?, fdinfo_value(body, "drm-resident-gtt:")?))
}

/// Numeric fdinfo field, scaled by its optional unit (DRM picks the unit per value).
fn fdinfo_value(body: &str, key: &str) -> Option<u64> {
    let mut parts = body.lines().find_map(|l| l.strip_prefix(key))?.split_whitespace();
    let value: u64 = parts.next()?.parse().ok()?;
    let scale = match parts.next() {
        Some("KiB") => 1024,
        Some("MiB") => 1024 * 1024,
        Some("GiB") => 1024 * 1024 * 1024,
        _ => 1,
    };
    Some(value * scale)
}

fn uptime_secs() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/uptime").ok()?;
    text.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn proc(pid: u32, started_at: f64, bytes: u64) -> WebProcess {
        WebProcess { pid, started_at, bytes }
    }

    fn hidden_since(state: &AppState, label: &str, at: Instant) {
        state.last_used.lock().unwrap().insert(label.to_string(), at);
    }

    /// Recycle target as `(label, bytes)`, with processes started at uptime 0.
    fn pick_bytes(state: &AppState, procs: &[WebProcess], now: Instant) -> Option<(String, u64)> {
        pick_recycle_target(state, procs, now, 60.0).map(|(l, p)| (l, p.bytes))
    }

    #[test]
    fn stat_line_with_spaces_in_comm_parses() {
        let line = "5734 (WebKitWebProces) S 4663 4663 4663 0 -1 4194560 1 0 0 0 \
                    10 5 0 0 20 0 30 0 123456 999 888";
        assert_eq!(parse_stat(line), Some(("WebKitWebProces".into(), 4663, 123_456)));
        let odd = "7 (a (b) c) R 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 42 0 0";
        assert_eq!(parse_stat(odd), Some(("a (b) c".into(), 1, 42)));
    }

    #[test]
    fn status_bytes_sum_rss_and_swap() {
        let body = "Name:\tWebKitWebProces\nVmRSS:\t   100 kB\nVmSwap:\t  2400 kB\n";
        assert_eq!(parse_status_bytes(body), 2500 * 1024);
    }

    #[test]
    fn gtt_is_read_from_drm_fdinfo_with_its_unit() {
        let kib = "pos:\t0\ndrm-client-id:\t101\ndrm-total-gtt:\t53284 KiB\ndrm-resident-gtt:\t2159064 KiB\n";
        assert_eq!(parse_gtt_fdinfo(kib), Some((101, 2_159_064 * 1024)));
        let mib = "drm-client-id:\t7\ndrm-resident-gtt:\t12 MiB\n";
        assert_eq!(parse_gtt_fdinfo(mib), Some((7, 12 * 1024 * 1024)));
        assert_eq!(parse_gtt_fdinfo("pos:\t0\nflags:\t02\n"), None);
    }

    #[test]
    fn visible_service_recycles_only_when_huge_and_unfocused() {
        let state = AppState::default();
        let t0 = Instant::now();
        state.web_pids.lock().unwrap().insert("svc-wa".into(), 1);
        *state.active_view.lock().unwrap() = Some("svc-wa".into());
        let huge = [proc(1, 0.0, 4 * GIB)];
        let later = t0 + BLUR_BEFORE_VISIBLE_RECYCLE;
        assert_eq!(pick_bytes(&state, &huge, later), None, "focused window");
        *state.window_blurred_at.lock().unwrap() = Some(t0);
        let soon = later - Duration::from_secs(1);
        assert_eq!(pick_bytes(&state, &huge, soon), None, "blurred too recently");
        assert_eq!(pick_bytes(&state, &huge, later), Some(("svc-wa".into(), 4 * GIB)));
        let small = [proc(1, 0.0, 2 * GIB)];
        assert_eq!(pick_bytes(&state, &small, later), None, "under the visible limit");
    }

    #[test]
    fn regaining_focus_clears_the_blur_mark() {
        let state = AppState::default();
        note_window_focus(&state, false);
        assert!(state.window_blurred_at.lock().unwrap().is_some());
        note_window_focus(&state, true);
        assert!(state.window_blurred_at.lock().unwrap().is_none());
    }

    #[test]
    fn processes_bind_to_the_preceding_spawn_mark() {
        let state = AppState::default();
        state.spawn_marks.lock().unwrap().extend([
            ("svc-whatsapp".to_string(), 100.0),
            ("svc-gmail".to_string(), 110.0),
        ]);
        let procs = [proc(1, 50.0, 0), proc(2, 100.4, 0), proc(3, 110.2, 0)];
        attribute_new_processes(&state, &procs, 115.0);
        let pids = state.web_pids.lock().unwrap();
        assert_eq!(pids.get("svc-whatsapp"), Some(&2));
        assert_eq!(pids.get("svc-gmail"), Some(&3));
        assert_eq!(pids.len(), 2, "the main UI process stays unattributed");
    }

    #[test]
    fn dead_pids_are_forgotten_and_stale_marks_pruned() {
        let state = AppState::default();
        state.web_pids.lock().unwrap().insert("svc-a".into(), 9);
        state.spawn_marks.lock().unwrap().push(("svc-b".into(), 10.0));
        attribute_new_processes(&state, &[], 100.0);
        assert!(state.web_pids.lock().unwrap().is_empty());
        assert!(state.spawn_marks.lock().unwrap().is_empty());
    }

    #[test]
    fn largest_hidden_idle_service_over_limit_is_picked() {
        let state = AppState::default();
        let t0 = Instant::now();
        let later = t0 + IDLE_BEFORE_RECYCLE;
        for (label, pid) in [("svc-wa", 1), ("svc-gmail", 2), ("svc-tg", 3)] {
            state.web_pids.lock().unwrap().insert(label.into(), pid);
            hidden_since(&state, label, t0);
        }
        let procs = [proc(1, 0.0, 3 * GIB), proc(2, 0.0, 2 * GIB), proc(3, 0.0, GIB)];
        assert_eq!(pick_bytes(&state, &procs, later), Some(("svc-wa".into(), 3 * GIB)));
    }

    #[test]
    fn recently_recycled_service_waits_for_the_cooldown() {
        let state = AppState::default();
        let t0 = Instant::now();
        state.web_pids.lock().unwrap().insert("svc-gmail".into(), 1);
        hidden_since(&state, "svc-gmail", t0);
        state.recycled_at.lock().unwrap().insert("svc-gmail".into(), t0);
        let procs = [proc(1, 0.0, 2 * GIB)];
        let soon = t0 + RECYCLE_COOLDOWN - Duration::from_secs(1);
        assert_eq!(pick_bytes(&state, &procs, soon), None);
        let later = t0 + RECYCLE_COOLDOWN;
        assert_eq!(pick_bytes(&state, &procs, later), Some(("svc-gmail".into(), 2 * GIB)));
    }

    #[test]
    fn huge_service_only_waits_for_the_short_cooldown() {
        let state = AppState::default();
        let t0 = Instant::now();
        state.web_pids.lock().unwrap().insert("svc-wa".into(), 1);
        hidden_since(&state, "svc-wa", t0);
        state.recycled_at.lock().unwrap().insert("svc-wa".into(), t0);
        let later = t0 + HUGE_RECYCLE_COOLDOWN;
        let soon = later - Duration::from_secs(1);
        let huge = [proc(1, 0.0, 4 * GIB)];
        assert_eq!(pick_bytes(&state, &huge, soon), None);
        assert_eq!(pick_bytes(&state, &huge, later), Some(("svc-wa".into(), 4 * GIB)));
        let over_limit_only = [proc(1, 0.0, PROCESS_LIMIT_BYTES + 1)];
        assert_eq!(pick_bytes(&state, &over_limit_only, later), None, "long cooldown");
    }

    #[test]
    fn only_an_uncorked_stream_of_the_process_counts_as_audio() {
        let listing = "Sink Input #1\n\tCorked: no\n\tProperties:\n\t\tmedia.name = \"x\"\n\n\
                       Sink Input #2\n\tCorked: yes\n\t\tapplication.process.id = \"42\"\n\n\
                       Sink Input #3\n\tCorked: no\n\t\tapplication.process.id = \"77\"\n";
        assert!(!has_uncorked_stream(listing, 42), "idle WhatsApp context");
        assert!(has_uncorked_stream(listing, 77), "call in progress");
        assert!(!has_uncorked_stream(listing, 7), "no partial pid match");
        assert!(!has_uncorked_stream("", 42));
    }

    #[test]
    fn session_id_is_read_from_maps() {
        let maps = "7f00-7f01 r--s 0 00:1f 1 /usr/lib/libc.so\n\
                    7f02-7f03 r--s 0 00:1f 2 /home/u/.local/share/bigbox/sessions/whatsapp/WebKitCache/x\n";
        assert_eq!(session_id_from_maps(maps), Some("whatsapp"));
        assert_eq!(session_id_from_maps("7f00-7f01 r--p 0 00:1f 1 /usr/lib/libc.so\n"), None);
    }

    #[test]
    fn active_recent_and_small_services_are_spared() {
        let state = AppState::default();
        let t0 = Instant::now();
        for (label, pid) in [("svc-wa", 1), ("svc-gmail", 2), ("svc-tg", 3)] {
            state.web_pids.lock().unwrap().insert(label.into(), pid);
            hidden_since(&state, label, t0);
        }
        *state.active_view.lock().unwrap() = Some("svc-wa".into());
        hidden_since(&state, "svc-gmail", t0 + IDLE_BEFORE_RECYCLE);
        let procs = [proc(1, 0.0, 3 * GIB), proc(2, 0.0, 2 * GIB), proc(3, 0.0, GIB / 2)];
        let later = t0 + IDLE_BEFORE_RECYCLE + Duration::from_secs(1);
        assert_eq!(pick_bytes(&state, &procs, later), None);
    }

    #[test]
    fn leftover_small_process_does_not_steal_the_service() {
        let label = || "svc-whatsapp".to_string();
        let procs = [proc(1, 0.0, GIB / 10), proc(2, 50.0, 3 * GIB)];
        let mut pids = std::collections::HashMap::from([(label(), 2)]);
        adopt_process(&mut pids, label(), &procs[0], &procs);
        assert_eq!(pids.get("svc-whatsapp"), Some(&2), "leftover is ignored");
        pids.insert(label(), 1);
        adopt_process(&mut pids, label(), &procs[1], &procs);
        assert_eq!(pids.get("svc-whatsapp"), Some(&2), "real process takes over");
        pids.insert(label(), 99);
        adopt_process(&mut pids, label(), &procs[0], &procs);
        assert_eq!(pids.get("svc-whatsapp"), Some(&1), "a dead owner is replaced");
    }

    #[test]
    fn session_hit_overrides_a_wrong_spawn_mark_guess() {
        let mut pids = std::collections::HashMap::from([("svc-gmail".to_string(), 7)]);
        bind_pid(&mut pids, "svc-whatsapp".into(), 7);
        assert_eq!(pids, std::collections::HashMap::from([("svc-whatsapp".to_string(), 7)]));
    }

    #[test]
    fn old_process_is_recycled_under_the_limit_after_an_hour_hidden() {
        let day = MAX_PROCESS_AGE.as_secs_f64();
        let small_old = proc(1, 0.0, GIB / 4);
        assert!(!needs_recycle(&small_old, IDLE_BEFORE_AGE_RECYCLE, day - 1.0));
        assert!(!needs_recycle(&small_old, IDLE_BEFORE_RECYCLE, day));
        assert!(needs_recycle(&small_old, IDLE_BEFORE_AGE_RECYCLE, day));
        assert!(needs_recycle(&proc(2, 0.0, 2 * GIB), IDLE_BEFORE_RECYCLE, 60.0));
    }
}
