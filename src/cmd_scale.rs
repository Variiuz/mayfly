//! `mayfly scale`: the loop behind `mayfly-scale.service`. Slots marked `scale=demand` keep no guest
//! ready. Every `SCALE_POLL_SECONDS` this loop lists the queued jobs on GitHub and starts a demand slot
//! for each job that no idle runner and no starting guest can take, as long as the host has room:
//! RAM (`MIN_FREE_RAM_GB`, counted against the RAM the running slots are given), the thin pool
//! (`MAX_POOL_PERCENT`) and, when set, `MAX_VCPU`. A demand slot runs one guest and ends; a guest whose
//! job went to another runner is destroyed after `SCALE_IDLE_MINUTES`. Of the demand slots that fit a job,
//! the smallest is started.

use crate::cmd_slot::{command_replaced, RENEW};
use crate::config::{self, is_demand, slot_opt, Config, Slot, Slots};
use crate::github::{jwt_from_file, GitHub, Runner};
use crate::out::R;
use crate::Ctx;
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::Write;

/// A job waiting for a runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    /// `runs-on` labels, lower case.
    pub labels: BTreeSet<String>,
    /// `created_at`; the oldest job gets a runner first.
    pub created: String,
}

/// What the loop asks GitHub.
pub trait ScaleApi {
    fn token(&self, c: &Config) -> Result<String, String>;
    /// `owner/name` of the repositories whose jobs count.
    fn repos(&self, c: &Config, token: &str) -> Result<Vec<String>, String>;
    /// The queued jobs of one repository.
    fn queued(&self, c: &Config, token: &str, repo: &str) -> Result<Vec<Queued>, String>;
    /// Our runners.
    fn runners(&self, c: &Config, token: &str) -> Result<Vec<Runner>, String>;
}

/// A slot as the plan sees it.
#[derive(Debug, Clone)]
pub struct SlotView {
    pub name: String,
    /// The runner's labels: `RUNNER_LABELS_BASE` and the slot's, lower case.
    pub labels: BTreeSet<String>,
    pub ram: i64,
    pub vcpu: i64,
    pub pod: bool,
    pub demand: bool,
    pub active: bool,
}

/// Room on the host for more guests.
#[derive(Debug, Clone, Copy)]
pub struct Room {
    /// GB: MemTotal less the RAM of the active slots, and MemAvailable; the smaller.
    pub free_ram: i64,
    pub min_free_ram: i64,
    pub vcpu_used: i64,
    /// None: no cap.
    pub max_vcpu: Option<i64>,
    /// The thin pool is below `MAX_POOL_PERCENT`.
    pub pool_ok: bool,
    /// Epoch seconds, to tell a runner that is starting from one that never came online.
    pub now: i64,
}

/// A registered runner that is not online yet counts as starting for this long; the slot replaces a
/// guest whose runner is not online after 10 minutes.
const STARTING_SECS: i64 = 10 * 60;

/// `<…>-<epoch>`: when the runner was registered.
fn registered_at(name: &str) -> Option<i64> {
    name.rsplit('-').next()?.parse().ok()
}

/// What one pass decided.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Demand slots to start, in order.
    pub start: Vec<String>,
    /// Queued jobs that a demand slot could take but the host has no room for.
    pub no_room: u32,
    /// The first reason there was no room.
    pub why: String,
}

fn label_set(base: &str, own: &str) -> BTreeSet<String> {
    base.split(',')
        .chain(own.split(','))
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty())
        .collect()
}

/// The slot a runner belongs to: names are `<prefix>-<slot>-<…>`; the longest slot name wins.
fn slot_of<'a>(runner: &str, prefix: &str, slots: &'a [SlotView]) -> Option<&'a SlotView> {
    let rest = runner.strip_prefix(prefix)?.strip_prefix('-')?;
    slots
        .iter()
        .filter(|s| {
            rest.strip_prefix(s.name.as_str())
                .is_some_and(|r| r.starts_with('-'))
        })
        .max_by_key(|s| s.name.len())
}

/// Which demand slots to start. A job is taken, in this order, by an idle runner, by a slot that is
/// starting a guest (active, no runner of it busy), then by a demand slot that is not running, while
/// there is room. A job no slot's labels cover is not ours (a hosted runner's, another pool's).
pub fn plan(
    jobs: &[Queued],
    slots: &[SlotView],
    runners: &[Runner],
    prefix: &str,
    room: Room,
) -> Plan {
    let mut supply: Vec<&BTreeSet<String>> = Vec::new();
    // A VM or container slot takes a job when its runner is online and idle, or registered in the last
    // minutes and not online yet (its guest is booting). A running slot with no such runner (a guest
    // that is stuck, a runner that never came online, a slot waiting for room) takes nothing, so the
    // job goes to a demand slot.
    for s in slots.iter().filter(|s| s.active && !s.pod) {
        let own: Vec<&Runner> = runners
            .iter()
            .filter(|r| slot_of(&r.name, prefix, slots).is_some_and(|o| o.name == s.name))
            .collect();
        if own.iter().any(|r| r.busy) {
            continue;
        }
        let ready = own.iter().any(|r| r.status == "online");
        let starting = own.iter().any(|r| {
            r.status != "online"
                && registered_at(&r.name).is_some_and(|t| room.now - t < STARTING_SECS)
        });
        if ready || starting {
            supply.push(&s.labels);
        }
    }
    for r in runners.iter().filter(|r| r.status == "online" && !r.busy) {
        if let Some(s) = slot_of(&r.name, prefix, slots).filter(|s| s.pod) {
            supply.push(&s.labels);
        }
    }
    let mut jobs: Vec<&Queued> = jobs.iter().collect();
    jobs.sort_by(|a, b| a.created.cmp(&b.created));
    let mut room = room;
    let mut plan = Plan::default();
    for job in jobs {
        if let Some(i) = supply.iter().position(|l| job.labels.is_subset(l)) {
            supply.remove(i);
            continue;
        }
        // The smallest slot that fits first, so a light job does not take a big slot that also has its
        // labels; slots.conf order among equals.
        let mut fits: Vec<&SlotView> = slots
            .iter()
            .filter(|s| s.demand && !s.active && !s.pod && job.labels.is_subset(&s.labels))
            .filter(|s| !plan.start.contains(&s.name))
            .collect();
        if fits.is_empty() {
            continue;
        }
        fits.sort_by_key(|s| (s.ram, s.vcpu));
        let mut fits = fits.into_iter();
        let mut why = String::new();
        let chosen = fits.find(|s| {
            if !room.pool_ok {
                why = "the thin pool is at MAX_POOL_PERCENT".to_string();
                return false;
            }
            if room.free_ram - s.ram < room.min_free_ram {
                why = format!(
                    "{} GB RAM left, a {} GB guest would leave less than {} GB",
                    room.free_ram, s.ram, room.min_free_ram
                );
                return false;
            }
            if room.max_vcpu.is_some_and(|m| room.vcpu_used + s.vcpu > m) {
                why = format!(
                    "{} of MAX_VCPU {} in use",
                    room.vcpu_used,
                    room.max_vcpu.unwrap_or(0)
                );
                return false;
            }
            true
        });
        match chosen {
            Some(s) => {
                room.free_ram -= s.ram;
                room.vcpu_used += s.vcpu;
                plan.start.push(s.name.clone());
            }
            None => {
                plan.no_room += 1;
                if plan.why.is_empty() {
                    plan.why = why;
                }
            }
        }
    }
    plan
}

/// `MemTotal` and `MemAvailable` in whole GB.
fn meminfo_gb(path: &str) -> (i64, i64) {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let field = |k: &str| {
        text.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<i64>().ok())
            .map_or(0, |kb| kb / 1_048_576)
    };
    (field("MemTotal:"), field("MemAvailable:"))
}

fn num(s: &str) -> i64 {
    s.trim().parse().unwrap_or(0)
}

pub fn views(c: &Config, slots: &Slots, active: &dyn Fn(&str) -> bool) -> Vec<SlotView> {
    slots
        .names()
        .iter()
        .filter_map(|n| slots.get(n))
        .map(|s: &Slot| SlotView {
            name: s.name.clone(),
            labels: label_set(c.get("RUNNER_LABELS_BASE"), &s.labels),
            ram: num(&s.ram),
            vcpu: num(&s.vcpu),
            pod: slot_opt("kind", &s.extra, "vm") == "pod",
            demand: is_demand(s),
            active: active(&s.name),
        })
        .collect()
}

/// The real GitHub, asked as the App.
pub struct AppScale;

impl ScaleApi for AppScale {
    fn token(&self, c: &Config) -> Result<String, String> {
        let jwt = jwt_from_file(c.get("APP_ID"), c.get("KEY_PATH")).map_err(|d| d.0)?;
        GitHub::new(c.get("API_URL")).install_token(&jwt, c.get("INSTALLATION_ID"), &c.scope)
    }

    fn repos(&self, c: &Config, token: &str) -> Result<Vec<String>, String> {
        let own: Vec<String> = c
            .get("SCALE_REPOS")
            .split([' ', ','])
            .filter(|r| !r.is_empty())
            .map(str::to_string)
            .collect();
        if !own.is_empty() {
            return Ok(own);
        }
        if let Some(r) = c.scope.strip_prefix("repos/") {
            return Ok(vec![r.to_string()]);
        }
        let gh = GitHub::new(c.get("API_URL"));
        let mut all = Vec::new();
        for page in 1..=10 {
            let v = gh.get(
                token,
                &format!("/installation/repositories?per_page=100&page={page}"),
            )?;
            let list = v
                .get("repositories")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for r in &list {
                let archived = r.get("archived") == Some(&Value::Bool(true));
                if let (Some(n), false) = (r.get("full_name").and_then(Value::as_str), archived) {
                    all.push(n.to_string());
                }
            }
            if list.len() < 100 {
                break;
            }
        }
        Ok(all)
    }

    fn queued(&self, c: &Config, token: &str, repo: &str) -> Result<Vec<Queued>, String> {
        let gh = GitHub::new(c.get("API_URL"));
        let mut out = Vec::new();
        // A run is `queued` until its first job starts and `in_progress` after; both can hold queued jobs.
        for status in ["queued", "in_progress"] {
            let v = gh.get(
                token,
                &format!("/repos/{repo}/actions/runs?status={status}&per_page=100"),
            )?;
            let runs = v
                .get("workflow_runs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for run in runs {
                let Some(id) = run.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let jobs = gh.get(
                    token,
                    &format!("/repos/{repo}/actions/runs/{id}/jobs?filter=latest&per_page=100"),
                )?;
                for j in jobs
                    .get("jobs")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                {
                    if j.get("status").and_then(Value::as_str) != Some("queued") {
                        continue;
                    }
                    let labels = j
                        .get("labels")
                        .and_then(Value::as_array)
                        .map(|l| {
                            l.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_ascii_lowercase)
                                .collect()
                        })
                        .unwrap_or_default();
                    let created = j
                        .get("created_at")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    out.push(Queued { labels, created });
                }
            }
        }
        Ok(out)
    }

    fn runners(&self, c: &Config, token: &str) -> Result<Vec<Runner>, String> {
        GitHub::new(c.get("API_URL")).runners(token, &c.scope, c.get("RUNNER_PREFIX"))
    }
}

/// `systemctl is-active` of every slot unit in one call, by slot name.
fn active_units(cx: &Ctx, names: &[&str]) -> Vec<bool> {
    let units: Vec<String> = names.iter().map(|n| format!("mayfly-slot@{n}")).collect();
    let mut args = vec!["is-active"];
    args.extend(units.iter().map(String::as_str));
    let r = cx.pve.run("systemctl", &args);
    let lines: Vec<&str> = r.stdout.lines().collect();
    names
        .iter()
        .enumerate()
        .map(|(i, _)| {
            matches!(
                lines.get(i),
                Some(&"active" | &"activating" | &"deactivating")
            )
        })
        .collect()
}

/// One pass: asks GitHub, plans and starts slots. The log line, when there is one.
pub fn pass(cx: &Ctx, c: &Config, gh: &dyn ScaleApi) -> Result<Vec<String>, String> {
    let slots = Slots::read(&cx.paths.slots_conf);
    let names = slots.names();
    let flags = active_units(cx, &names);
    let is_active = |n: &str| names.iter().position(|m| *m == n).is_some_and(|i| flags[i]);
    let views = views(c, &slots, &is_active);
    if !views.iter().any(|s| s.demand) {
        return Ok(Vec::new());
    }
    let token = gh.token(c)?;
    let mut jobs = Vec::new();
    // One repository GitHub refuses (no Actions permission there) does not stop the others.
    let mut refused = Vec::new();
    for repo in gh.repos(c, &token)? {
        match gh.queued(c, &token, &repo) {
            Ok(j) => jobs.extend(j),
            Err(e) => refused.push(e),
        }
    }
    let refusal = (!refused.is_empty()).then(|| {
        format!(
            "scale: cannot read queued jobs: {} (the App needs Repository permissions › Actions: Read-only; mayfly check)",
            refused.join("; ")
        )
    });
    // Nothing queued: no runner list, no `pvesh` (Proxmox Perl) for the pool.
    if jobs.is_empty() {
        return Ok(refusal.into_iter().collect());
    }
    let runners = gh.runners(c, &token)?;
    let (total, avail) = meminfo_gb(cx.meminfo);
    let given: i64 = views.iter().filter(|s| s.active).map(|s| s.ram).sum();
    let room = Room {
        free_ram: (total - given).min(avail),
        min_free_ram: c.number("MIN_FREE_RAM_GB").unwrap_or(0),
        vcpu_used: views.iter().filter(|s| s.active).map(|s| s.vcpu).sum(),
        max_vcpu: c.number("MAX_VCPU"),
        pool_ok: cx
            .pve
            .pool_percent(cx.node, c.get("STORAGE"))
            .is_some_and(|p| c.number("MAX_POOL_PERCENT").is_none_or(|m| p < m)),
        now: crate::github::now() as i64,
    };
    let p = plan(&jobs, &views, &runners, c.get("RUNNER_PREFIX"), room);
    let mut log: Vec<String> = refusal.into_iter().collect();
    for s in &p.start {
        let code = cx
            .pve
            .run(
                "systemctl",
                &["start", "--no-block", &format!("mayfly-slot@{s}")],
            )
            .code;
        if code == 0 {
            log.push(format!("scale: starting {s} for a queued job"));
        } else {
            log.push(format!(
                "scale: could not start mayfly-slot@{s} (systemctl {code})"
            ));
        }
    }
    if p.no_room > 0 {
        log.push(format!(
            "scale: {} queued job(s) wait: {}",
            p.no_room, p.why
        ));
    }
    Ok(log)
}

/// `mayfly scale`: passes until stopped. A pass that fails is logged and tried again next time.
pub fn run(cx: &Ctx, w: &mut dyn Write) -> R<i32> {
    let mut last_quiet: Vec<String> = Vec::new();
    let mut cached: Option<(Option<std::time::SystemTime>, Config)> = None;
    let mut last_err = String::new();
    loop {
        if command_replaced(cx.paths) {
            let _ = writeln!(
                w,
                "scale: mayfly was updated; going on with the new command"
            );
            return Ok(RENEW);
        }
        // pool.env is read again only when it changed: loading it asks `pvesm` (Proxmox Perl, ~1 s CPU).
        let stamp = std::fs::metadata(&cx.paths.pool_env)
            .and_then(|m| m.modified())
            .ok();
        if cached.as_ref().is_none_or(|(s, _)| *s != stamp) {
            cached = Some((stamp, config::load(cx.paths, cx.pve, cx.node, true)?.0));
        }
        let c = &cached.as_ref().expect("loaded above").1;
        match pass(cx, c, &AppScale) {
            Ok(lines) => {
                last_err.clear();
                // A wait or a refusal is logged when it changes, not every pass.
                let quiet =
                    |l: &String| l.contains(" wait: ") || l.starts_with("scale: cannot read");
                for l in &lines {
                    if !(quiet(l) && last_quiet.contains(l)) {
                        let _ = writeln!(w, "{l}");
                    }
                }
                last_quiet = lines.into_iter().filter(quiet).collect();
            }
            Err(e) => {
                if e != last_err {
                    let _ = writeln!(w, "scale: cannot ask GitHub: {e}");
                    last_err = e;
                }
            }
        }
        let _ = w.flush();
        let secs = c.number("SCALE_POLL_SECONDS").unwrap_or(30).clamp(10, 600) as u64;
        cx.pve.nap(secs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(l: &str) -> BTreeSet<String> {
        label_set("self-hosted,Linux,X64", l)
    }

    fn slot(name: &str, labels: &str, ram: i64, demand: bool, active: bool) -> SlotView {
        SlotView {
            name: name.to_string(),
            labels: set(labels),
            ram,
            vcpu: 4,
            pod: false,
            demand,
            active,
        }
    }

    fn job(labels: &str, created: &str) -> Queued {
        Queued {
            labels: labels.split(',').map(str::to_string).collect(),
            created: created.to_string(),
        }
    }

    fn runner(name: &str, status: &str, busy: bool) -> Runner {
        Runner {
            name: name.to_string(),
            status: status.to_string(),
            busy,
        }
    }

    fn room(free: i64) -> Room {
        Room {
            free_ram: free,
            min_free_ram: 8,
            vcpu_used: 0,
            max_vcpu: None,
            pool_ok: true,
            now: 20_000,
        }
    }

    fn pool() -> Vec<SlotView> {
        vec![
            slot("light-1", "light", 4, false, true),
            slot("light-2", "light", 4, true, false),
            slot("light-3", "light", 4, true, false),
            slot("heavy-1", "heavy", 32, true, false),
        ]
    }

    #[test]
    fn an_idle_warm_slot_takes_the_first_job() {
        let jobs = [
            job("self-hosted,light", "2026-12-09T10:00:02Z"),
            job("self-hosted,light", "2026-12-09T10:00:01Z"),
        ];
        let p = plan(
            &jobs,
            &pool(),
            &[runner("ci-light-1-1", "online", false)],
            "ci",
            room(100),
        );
        assert_eq!(p.start, ["light-2"]);
        // light-1 is busy: both jobs need a demand slot.
        let p = plan(
            &jobs,
            &pool(),
            &[runner("ci-light-1-1", "online", true)],
            "ci",
            room(100),
        );
        assert_eq!(p.start, ["light-2", "light-3"]);
    }

    #[test]
    fn a_starting_demand_slot_counts_as_supply() {
        let mut s = pool();
        s[1].active = true; // light-2 is booting: its runner is registered, not online yet
        let jobs = [job("self-hosted,light", "1")];
        let r = [
            runner("ci-light-1-1", "online", true),
            runner("ci-light-2-19900", "offline", false),
        ];
        assert!(plan(&jobs, &s, &r, "ci", room(100)).start.is_empty());
    }

    #[test]
    fn a_running_slot_without_a_live_runner_takes_no_job() {
        let jobs = [job("self-hosted,light", "1")];
        // light-1 runs, but its runner went offline 20 min ago, or it has none at all.
        for r in [vec![runner("ci-light-1-18800", "offline", false)], vec![]] {
            assert_eq!(plan(&jobs, &pool(), &r, "ci", room(100)).start, ["light-2"]);
        }
    }

    #[test]
    fn jobs_no_slot_covers_are_not_ours() {
        let jobs = [job("ubuntu-latest", "1"), job("self-hosted,windows", "2")];
        let p = plan(&jobs, &pool(), &[], "ci", room(100));
        assert_eq!(p, Plan::default());
    }

    #[test]
    fn labels_are_matched_without_case() {
        let jobs = [job("self-hosted,linux,x64,heavy", "1")];
        let busy = [runner("ci-light-1-1", "online", true)];
        assert_eq!(
            plan(&jobs, &pool(), &busy, "ci", room(100)).start,
            ["heavy-1"]
        );
    }

    #[test]
    fn no_room_is_counted_and_said() {
        let jobs = [job("heavy", "1"), job("light", "2")];
        let busy = [runner("ci-light-1-1", "online", true)];
        let p = plan(&jobs, &pool(), &busy, "ci", room(20));
        assert_eq!(p.start, ["light-2"]);
        assert_eq!(p.no_room, 1);
        assert_eq!(
            p.why,
            "20 GB RAM left, a 32 GB guest would leave less than 8 GB"
        );
        let mut r = room(100);
        r.pool_ok = false;
        let p = plan(&jobs, &pool(), &busy, "ci", r);
        assert_eq!((p.start.len(), p.no_room), (0, 2));
        let mut r = room(100);
        r.max_vcpu = Some(6);
        r.vcpu_used = 4;
        assert_eq!(
            plan(&jobs, &pool(), &busy, "ci", r).why,
            "4 of MAX_VCPU 6 in use"
        );
    }

    #[test]
    fn the_smallest_fitting_slot_is_started() {
        let s = vec![
            slot("big-1", "big,light", 24, true, false),
            slot("light-1", "light", 6, true, false),
        ];
        assert_eq!(
            plan(&[job("light", "1")], &s, &[], "ci", room(100)).start,
            ["light-1"]
        );
        assert_eq!(
            plan(&[job("big", "1")], &s, &[], "ci", room(100)).start,
            ["big-1"]
        );
        // With the small one taken, a big slot takes the light job.
        let two = [job("light", "1"), job("light", "2")];
        assert_eq!(
            plan(&two, &s, &[], "ci", room(100)).start,
            ["light-1", "big-1"]
        );
    }

    #[test]
    fn ram_is_used_up_within_a_pass() {
        let jobs = [job("light", "1"), job("light", "2")];
        let busy = [runner("ci-light-1-1", "online", true)];
        let p = plan(&jobs, &pool(), &busy, "ci", room(14));
        assert_eq!((p.start.len(), p.no_room), (1, 1));
    }

    #[test]
    fn runner_names_map_to_the_longest_slot() {
        let s = vec![
            slot("light", "a", 1, false, true),
            slot("light-1", "a", 1, false, true),
            slot("light-10", "a", 1, false, true),
        ];
        let of = |n: &str| slot_of(n, "ci", &s).map(|v| v.name.clone());
        assert_eq!(of("ci-light-10-17000").as_deref(), Some("light-10"));
        assert_eq!(of("ci-light-1-17000").as_deref(), Some("light-1"));
        assert_eq!(of("ci-light-17000").as_deref(), Some("light"));
        assert_eq!(of("other-light-1-1"), None);
    }

    #[test]
    fn idle_pod_runners_are_supply() {
        let mut s = pool();
        s.push(SlotView {
            pod: true,
            ..slot("pods-1", "light", 36, false, true)
        });
        let jobs = [job("light", "1")];
        let r = [
            runner("ci-light-1-1", "online", true),
            runner("ci-pods-1-2", "online", false),
        ];
        assert!(plan(&jobs, &s, &r, "ci", room(100)).start.is_empty());
    }
}
