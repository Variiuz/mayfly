//! `mayfly status`: slots, guests, jobs, pool fill, free RAM and templates.

use crate::cmd_update::status_text;
use crate::config::{self, slot_opt, Config, Slots};
use crate::github::{self, GitHub, Runner};
use crate::out::{Colour, Out, R};
use crate::pve::{config_description, guest_kind};
use crate::Ctx;
use std::io::Write;

/// Free RAM in whole GB (`MemAvailable`), "" when the file has no such line.
pub fn free_ram_gb(meminfo: &str) -> String {
    let text = std::fs::read_to_string(meminfo).unwrap_or_default();
    text.lines()
        .find(|l| l.starts_with("MemAvailable:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|kb| kb.parse::<u64>().ok())
        .map(|kb| (kb / 1_048_576).to_string())
        .unwrap_or_default()
}

/// Our runners on GitHub; None when GitHub cannot be asked (no key, no token, an error).
fn github_runners(c: &Config) -> Option<Vec<Runner>> {
    let jwt = github::jwt_from_file(c.get("APP_ID"), c.get("KEY_PATH")).ok()?;
    let gh = GitHub::new(c.get("API_URL"));
    let token = gh
        .install_token(&jwt, c.get("INSTALLATION_ID"), &c.scope)
        .ok()?;
    gh.runners(&token, &c.scope, c.get("RUNNER_PREFIX")).ok()
}

/// GitHub's view of a slot: for a pod `<online+busy>/<total>` of its runners (or none); for a VM or
/// container the runner named in the guest's description: busy, online, offline or none; `-` when
/// the description names no runner.
fn github_state(
    cx: &Ctx,
    c: &Config,
    runners: &[Runner],
    name: &str,
    vmid: &str,
    kind: &str,
) -> String {
    if kind == "pod" {
        let own = format!("{}-{name}-", c.get("RUNNER_PREFIX"));
        let (mut on, mut off, mut busy) = (0, 0, 0);
        for r in runners.iter().filter(|r| r.name.starts_with(&own)) {
            if r.status == "online" && r.busy {
                busy += 1;
            } else if r.status == "online" {
                on += 1;
            } else {
                off += 1;
            }
        }
        if on + off + busy == 0 {
            return "none".to_string();
        }
        return format!("{}/{}", on + busy, on + off + busy);
    }
    let described = guest_kind(&cx.paths.pve_etc, vmid)
        .and_then(|k| config_description(&cx.paths.pve_etc, k, vmid))
        .and_then(|d| {
            d.lines().find_map(|l| {
                let rest = l.strip_prefix("runner ")?;
                Some(rest.split([' ', ',']).next().unwrap_or("").to_string())
            })
        })
        .unwrap_or_default();
    if described.is_empty() {
        return "-".to_string();
    }
    match runners.iter().find(|r| r.name == described) {
        Some(r) if r.status == "online" && r.busy => "busy",
        Some(r) if r.status == "online" => "online",
        Some(r) if r.status == "offline" => "offline",
        _ => "none",
    }
    .to_string()
}

/// `systemctl is-active` of every slot's unit in one call: one answer per unit, in order. Empty
/// answers when systemctl prints a different number of lines.
fn service_states(cx: &Ctx, names: &[&str]) -> Vec<String> {
    let units: Vec<String> = names.iter().map(|n| format!("mayfly-slot@{n}")).collect();
    let mut args = vec!["is-active"];
    args.extend(units.iter().map(String::as_str));
    let r = cx.pve.run("systemctl", &args);
    let lines: Vec<String> = r.stdout.lines().map(str::to_string).collect();
    if lines.len() == names.len() {
        lines
    } else {
        vec![String::new(); names.len()]
    }
}

pub fn run(cx: &Ctx, out: &Out, w: &mut dyn Write) -> R<i32> {
    let (c, _) = config::load(cx.paths, cx.pve, cx.node, true)?;
    let slots = Slots::read(&cx.paths.slots_conf);
    let has_content = std::fs::metadata(&cx.paths.slots_conf)
        .map(|m| m.len() > 0)
        .unwrap_or(false);
    if !has_content || slots.names().is_empty() {
        out.warn(w, &format!("no slots in {}", cx.paths.slots_conf));
        return Ok(0);
    }
    let runners = github_runners(&c);
    let _ = writeln!(
        w,
        "{}{:<10} {:<6} {:<4} {:<22} {:<7} {:<9} {:<8} {:<6} GITHUB{}",
        out.dim(),
        "SLOT",
        "VMID",
        "KIND",
        "LABELS",
        "SIZE",
        "SERVICE",
        "GUEST",
        "JOB",
        out.reset()
    );
    let mut stuck = 0;
    let services = service_states(cx, &slots.names());
    for (i, name) in slots.names().into_iter().enumerate() {
        let Some(slot) = slots.get(name) else {
            continue;
        };
        let kind = slot_opt("kind", &slot.extra, "vm");
        // Read from the config file and the qemu pid or lxc-info: no `qm status` (Perl) per slot.
        let gk = guest_kind(&cx.paths.pve_etc, &slot.vmid);
        let state = match gk {
            Some(_) if cx.pve.guest_running(gk, &slot.vmid) => "running",
            Some(_) => "stopped",
            None => "",
        };
        let gh = match &runners {
            None => "?".to_string(),
            Some(list) if state == "running" => github_state(cx, &c, list, name, &slot.vmid, &kind),
            Some(_) => "-".to_string(),
        };
        let mut job = "-".to_string();
        if state == "running" && kind == "pod" {
            job = format!("{} containers", slot_opt("containers", &slot.extra, "?"));
        } else if state == "running" {
            // GitHub knows whether its runner is busy; the guest is asked (up to 15 s) only when
            // GitHub does not know the runner or cannot be asked.
            let active = match gh.as_str() {
                "busy" => true,
                "online" => false,
                _ => gk.is_some_and(|k| cx.pve.job_active(k, &slot.vmid)),
            };
            job = if active { "busy" } else { "idle" }.to_string();
        }
        let mut svc = services.get(i).cloned().unwrap_or_default();
        // A demand slot that is not running waits for a queued job.
        if svc == "inactive" && config::is_demand(slot) {
            svc = "standby".to_string();
        }
        let svc = out.paint(
            &svc,
            9,
            &[
                ("active", Colour::Grn),
                ("failed", Colour::Red),
                ("activating", Colour::Blu),
                ("deactivating", Colour::Yel),
            ],
        );
        let guest = out.paint(
            if state.is_empty() { "none" } else { state },
            8,
            &[("running", Colour::Grn)],
        );
        let job = out.paint(&job, 6, &[("busy", Colour::Blu), ("idle", Colour::Dim)]);
        if gh == "offline" || gh == "none" || gh.starts_with("0/") {
            stuck += 1;
        }
        let gh = out.paint(
            &gh,
            0,
            &[
                ("online", Colour::Grn),
                ("busy", Colour::Blu),
                ("offline", Colour::Red),
                ("none", Colour::Red),
            ],
        );
        let _ = writeln!(
            w,
            "{:<10} {:<6} {:<4} {:<22} {:<7} {} {} {} {}",
            name,
            slot.vmid,
            kind,
            slot.labels,
            format!("{}c/{}G", slot.vcpu, slot.ram),
            svc,
            guest,
            job,
            gh
        );
    }
    let _ = writeln!(w);
    if runners.is_none() {
        out.warn(w, "could not list the runners on GitHub (mayfly check)");
    }
    if stuck > 0 {
        out.warn(
            w,
            &format!("{stuck} running guest(s) have no online runner on GitHub; a job VM that boots but never registers points at the template (mayfly check)"),
        );
    }
    let pct = cx
        .pve
        .pool_percent(cx.node, c.get("STORAGE"))
        .map(|p| p.to_string())
        .unwrap_or_default();
    let (d, z) = (out.dim(), out.reset());
    let _ = writeln!(
        w,
        "{d}{:<10}{z} {} {}% used, limit {}%",
        "storage",
        c.get("STORAGE"),
        pct,
        c.get("MAX_POOL_PERCENT")
    );
    let _ = writeln!(
        w,
        "{d}{:<10}{z} {} GB free, {} GB kept for the host",
        "ram",
        free_ram_gb(cx.meminfo),
        c.get("MIN_FREE_RAM_GB")
    );
    let or_none = |s: &str| {
        if s.is_empty() {
            "none".to_string()
        } else {
            s.to_string()
        }
    };
    let next = |s: &str| {
        if s.is_empty() {
            String::new()
        } else {
            format!(", next {s}")
        }
    };
    let _ = writeln!(
        w,
        "{d}{:<10}{z} {}{}, profile {}",
        "template",
        or_none(c.get("TEMPLATE_VMID")),
        next(c.get("NEXT_TEMPLATE_VMID")),
        c.get("PROFILE")
    );
    let (lxc, lxc_next) = (c.get("LXC_TEMPLATE_VMID"), c.get("NEXT_LXC_TEMPLATE_VMID"));
    if !lxc.is_empty() || !lxc_next.is_empty() {
        let _ = writeln!(w, "{d}{:<10}{z} {}{}", "lxc", or_none(lxc), next(lxc_next));
    }
    let demand = slots
        .names()
        .iter()
        .filter(|n| slots.get(n).is_some_and(config::is_demand))
        .count();
    if demand > 0 {
        let state = cx.pve.service_state("mayfly-scale.service");
        let _ = writeln!(
            w,
            "{d}{:<10}{z} mayfly-scale {}, {demand} demand slot(s), up to {} idle min",
            "scale",
            if state.is_empty() { "unknown" } else { &state },
            c.get("SCALE_IDLE_MINUTES")
        );
    }
    let _ = writeln!(w, "{d}{:<10}{z} {}", "update", status_text(cx.paths));
    Ok(0)
}
