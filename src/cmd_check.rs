//! `mayfly check`: App key, storage, network, template; changes nothing.

use crate::cmd_slot::engine_key;
use crate::config::{self, slot_opt, Config, Slots};
use crate::github::{self, GitHub};
use crate::out::{die, Kind, Out, R};
use crate::pve::{guest_kind, vmid_node};
use crate::Ctx;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

struct Tally<'a> {
    out: &'a Out,
    warn: u32,
    bad: u32,
}

impl Tally<'_> {
    fn item(&mut self, w: &mut dyn Write, kind: Kind, label: &str, text: &str) {
        match kind {
            Kind::Ok => {}
            Kind::Warn => self.warn += 1,
            Kind::Bad => self.bad += 1,
        }
        self.out.item(w, kind, label, text);
    }
}

/// `is_template`: the guest's config has a line starting `template: 1`.
fn is_template(cx: &Ctx, id: &str) -> bool {
    guest_kind(&cx.paths.pve_etc, id)
        .and_then(|k| cx.pve.guest_config(k, id))
        .is_some_and(|cfg| cfg.lines().any(|l| l.starts_with("template: 1")))
}

/// LVM writes a metadata archive for every clone and destroy and keeps it `backup/retain_days` (30 by
/// default): a job host piles up tens of thousands of files on its root disk. A note when retain_days is
/// over 7, with the size of the archive (`MAYFLY_LVM_ARCHIVE`, default /etc/lvm/archive); none without LVM.
/// Size alone does not warn: a busy host holds GBs even at retain_days = 3.
pub fn lvm_archive_note(cx: &Ctx, dir: &str) -> Option<String> {
    let r = cx
        .pve
        .run("lvmconfig", &["--type", "full", "backup/retain_days"]);
    if r.code != 0 {
        return None;
    }
    let days: u64 = r
        .stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("retain_days="))
        .and_then(|v| v.trim().parse().ok())?;
    let (mut files, mut bytes) = (0u64, 0u64);
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    files += 1;
                    bytes += m.len();
                }
            }
        }
    }
    let mb = bytes / 1_048_576;
    (days > 7).then(|| {
        format!(
            "{dir} holds {files} files ({mb} MB), kept {days} days: every clone and destroy adds one. Set retain_days = 3 (1 on a busy host) in the backup section of /etc/lvm/lvm.conf"
        )
    })
}

/// `built_by_mayfly`: a template `mayfly template build` made (description `profile <name>`).
pub fn built_by_mayfly(cx: &Ctx, id: &str) -> bool {
    guest_kind(&cx.paths.pve_etc, id)
        .and_then(|k| cx.pve.guest_config(k, id))
        .is_some_and(|cfg| cfg.lines().any(|l| l.starts_with("description: profile")))
}

/// The folder of a template profile: /etc/mayfly/profiles/<name> first, then the shipped ones.
fn find_profile(cx: &Ctx, name: &str) -> bool {
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    valid
        && [
            format!("{}/profiles/{name}", cx.paths.conf_dir),
            format!("{}/profiles/{name}", cx.paths.share),
        ]
        .iter()
        .any(|d| Path::new(d).is_dir())
}

fn used_elsewhere(cx: &Ctx, vmid: &str) -> Option<String> {
    vmid_node(&cx.paths.pve_etc, vmid).filter(|n| n != cx.node)
}

fn github_items(cx: &Ctx, c: &Config, t: &mut Tally, w: &mut dyn Write) -> R<()> {
    let (app_id, key_path, scope) = (c.get("APP_ID"), c.get("KEY_PATH"), c.scope.as_str());
    if app_id.is_empty() {
        return die(format!("APP_ID is empty in {}", cx.paths.pool_env));
    }
    if fs::File::open(key_path).is_err() {
        return die(format!(
            "{key_path} missing: put the GitHub App's private key there"
        ));
    }
    let gh = GitHub::new(c.get("API_URL"));
    let jwt = github::jwt_from_file(app_id, key_path)?;
    let Ok(app) = gh.app_slug(&jwt) else {
        return die(format!(
            "GitHub refused the App key; check APP_ID and {key_path}"
        ));
    };
    let Ok(token) = gh.install_token(&jwt, c.get("INSTALLATION_ID"), scope) else {
        return die(format!(
            "App {app} has no installation token for {scope}; is it installed there?"
        ));
    };
    let Ok(count) = gh.runner_count(&token, scope) else {
        return die(format!(
            "App {app} cannot list the runners of {scope}; check its permissions"
        ));
    };
    let target = scope.split_once('/').map(|x| x.1).unwrap_or(scope);
    t.item(
        w,
        Kind::Ok,
        "GitHub",
        &format!("App {app}, {count} runners in {target}"),
    );
    let slots = Slots::read(&cx.paths.slots_conf);
    if slots
        .names()
        .iter()
        .any(|n| slots.get(n).is_some_and(config::is_demand))
    {
        scale_items(c, &gh, &app, &token, t, w);
    }
    Ok(())
}

/// Demand slots need the queued jobs: the App must list its repositories and read their workflow runs
/// (Repository permissions › Actions: Read-only). A warning, not a problem: warm slots work without it,
/// and `mayfly update` must not roll back over it.
fn scale_items(c: &Config, gh: &GitHub, app: &str, token: &str, t: &mut Tally, w: &mut dyn Write) {
    use crate::cmd_scale::{AppScale, ScaleApi};
    let repos = match AppScale.repos(c, token) {
        Ok(r) if !r.is_empty() => r,
        Ok(_) => {
            t.item(
                w,
                Kind::Warn,
                "scale",
                &format!("App {app} sees no repository, so no queued job can start a demand slot: give it access to the repositories (org Settings › GitHub Apps › Configure › Repository access)"),
            );
            return;
        }
        Err(e) => {
            t.item(
                w,
                Kind::Warn,
                "scale",
                &format!("App {app} cannot list its repositories ({e})"),
            );
            return;
        }
    };
    let mut denied = Vec::new();
    for r in &repos {
        if let Err(e) = gh.get(token, &format!("/repos/{r}/actions/runs?per_page=1")) {
            denied.push(format!("{r} ({e})"));
        }
    }
    if denied.is_empty() {
        t.item(
            w,
            Kind::Ok,
            "scale",
            &format!("queued jobs readable in {} repositories", repos.len()),
        );
    } else {
        t.item(
            w,
            Kind::Warn,
            "scale",
            &format!(
                "App {app} cannot read workflow runs of {}: give it Repository permissions › Actions: Read-only, then accept the request in the org's GitHub Apps settings",
                denied.join(", ")
            ),
        );
    }
}

pub fn run(cx: &Ctx, out: &Out, w: &mut dyn Write) -> R<i32> {
    let (c, issues) = config::load(cx.paths, cx.pve, cx.node, false)?;
    let mut t = Tally {
        out,
        warn: 0,
        bad: 0,
    };
    github_items(cx, &c, &mut t, w)?;
    for i in issues.iter().take(5) {
        t.item(
            w,
            Kind::Warn,
            "pool.env",
            &format!(
                "line {}: {}; the next Mayfly reads pool.env as plain KEY=value",
                i.line, i.reason
            ),
        );
    }
    if issues.len() > 5 {
        t.item(
            w,
            Kind::Warn,
            "pool.env",
            &format!(
                "and {} more lines that are not plain KEY=value",
                issues.len() - 5
            ),
        );
    }

    if !c.get("SLOT_ENGINE").is_empty() {
        t.item(
            w,
            Kind::Warn,
            "pool.env",
            &format!(
                "SLOT_ENGINE={} is no longer used (every slot runs the same loop); remove the line",
                c.get("SLOT_ENGINE")
            ),
        );
    }

    let (pool_env, storage) = (cx.paths.pool_env.as_str(), c.get("STORAGE"));
    if cx.pve.storage_exists(storage) {
        // A failing pvesh ends the Bash version silently; this one says so.
        let Some(p) = cx.pve.pool_percent(cx.node, storage) else {
            return die(format!("could not read the usage of {storage} (pvesh)"));
        };
        let max = c.get("MAX_POOL_PERCENT");
        if c.number("MAX_POOL_PERCENT").is_some_and(|m| p >= m) {
            t.item(
                w,
                Kind::Warn,
                "storage",
                &format!("{storage} {p}% used, over the {max}% limit: no new VMs"),
            );
        } else {
            t.item(w, Kind::Ok, "storage", &format!("{storage} {p}% used"));
        }
    } else {
        t.item(
            w,
            Kind::Bad,
            "storage",
            &format!("{storage} not found (STORAGE in {pool_env})"),
        );
    }

    let archive = crate::config::env_or("MAYFLY_LVM_ARCHIVE", "/etc/lvm/archive");
    if let Some(text) = lvm_archive_note(cx, &archive) {
        t.item(w, Kind::Warn, "lvm", &text);
    }

    let (bridge, vlan, gateway) = (c.get("BRIDGE"), c.get("VLAN"), c.get("GATEWAY"));
    if cx.pve.bridge_exists(bridge) {
        let vlan_part = if vlan.is_empty() {
            String::new()
        } else {
            format!(", VLAN {vlan}")
        };
        let gw_part = if gateway.is_empty() {
            String::new()
        } else {
            format!(", gateway {gateway}")
        };
        t.item(
            w,
            Kind::Ok,
            "network",
            &format!("{bridge}{vlan_part}{gw_part}"),
        );
    } else {
        t.item(
            w,
            Kind::Bad,
            "network",
            &format!("bridge {bridge} not found (BRIDGE in {pool_env})"),
        );
    }

    if c.get("FIREWALL") != "yes" {
        t.item(
            w,
            Kind::Ok,
            "firewall",
            "off (FIREWALL=no): isolate job VMs by VLAN or on the host",
        );
    } else if cx.pve.firewall_status().contains("enabled") {
        t.item(w, Kind::Ok, "firewall", "job VMs reach the internet only");
    } else {
        let isolates = if vlan.is_empty() {
            String::new()
        } else {
            format!(" (VLAN {vlan} still isolates)")
        };
        t.item(
            w,
            Kind::Warn,
            "firewall",
            &format!("cluster firewall is off, so the per-VM rules do nothing{isolates}"),
        );
    }

    let template = c.get("TEMPLATE_VMID");
    if !template.is_empty() && is_template(cx, template) {
        t.item(w, Kind::Ok, "template", template);
    } else {
        t.item(
            w,
            Kind::Warn,
            "template",
            "none yet: mayfly template build, then mayfly template promote <vmid>",
        );
    }

    for id in template
        .split_whitespace()
        .chain(c.get("NEXT_TEMPLATE_VMID").split_whitespace())
    {
        if is_template(cx, id) && !built_by_mayfly(cx, id) {
            t.item(
                w,
                Kind::Bad,
                "template",
                &format!(
                    "{id} was not built by mayfly template build; its jobs may never start. Build one and promote it"
                ),
            );
        }
    }

    let profile = c.get("PROFILE");
    if find_profile(cx, profile) {
        t.item(w, Kind::Ok, "profile", profile);
    } else {
        t.item(
            w,
            Kind::Bad,
            "profile",
            &format!(
                "{profile} not found in {}/profiles or {}/profiles",
                cx.paths.conf_dir, cx.paths.share
            ),
        );
    }

    let slots = Slots::read(&cx.paths.slots_conf);
    let mut n = 0;
    let mut demand = 0;
    for name in slots.names() {
        n += 1;
        let Some(slot) = slots.get(name) else {
            continue;
        };
        if let Some(node) = used_elsewhere(cx, &slot.vmid) {
            t.item(
                w,
                Kind::Bad,
                name,
                &format!("VMID {} is taken on node {node}", slot.vmid),
            );
        }
        let kind = slot_opt("kind", &slot.extra, "vm");
        match kind.as_str() {
            "vm" | "pod" => {}
            "lxc" => {
                if !cx.pve.has_command("lxc-attach") {
                    t.item(w, Kind::Bad, name, "kind=lxc, but lxc-attach is missing");
                }
                if slot_opt("template", &slot.extra, "").is_empty()
                    && c.get("LXC_TEMPLATE_VMID").is_empty()
                {
                    t.item(
                        w,
                        Kind::Warn,
                        name,
                        "kind=lxc, no container template yet: mayfly template build --lxc",
                    );
                }
            }
            _ => t.item(
                w,
                Kind::Bad,
                name,
                &format!("unknown kind={kind} (vm, pod or lxc)"),
            ),
        }
        match slot_opt("scale", &slot.extra, "always").as_str() {
            "always" => {}
            "demand" if kind == "pod" => t.item(
                w,
                Kind::Bad,
                name,
                "scale=demand works for vm and lxc slots, not pods",
            ),
            "demand" => demand += 1,
            v => t.item(w, Kind::Bad, name, &format!("scale={v} (always or demand)")),
        }
        if let Some(v) = engine_key(&slot.extra) {
            t.item(
                w,
                Kind::Warn,
                name,
                &format!("engine={v} is no longer used; remove it from the slot's line"),
            );
        }
        let pinned = slot_opt("template", &slot.extra, "");
        if !pinned.is_empty() && !is_template(cx, &pinned) {
            t.item(
                w,
                Kind::Bad,
                name,
                &format!("template={pinned} is not a template"),
            );
        }
        for e in slot.envspec.replace(',', " ").split_whitespace() {
            if e == "no" || e == "-" {
                continue;
            }
            let file = format!("{}/{e}.env", cx.paths.env_dir);
            if !fs::metadata(&file).map(|m| m.len() > 0).unwrap_or(false) {
                t.item(w, Kind::Warn, name, &format!("env {e}: {file} is missing"));
            }
        }
    }
    if demand > 0 && !cx.pve.unit_active("mayfly-scale.service") {
        t.item(
            w,
            Kind::Warn,
            "scale",
            &format!("{demand} scale=demand slot(s), mayfly-scale is not running: mayfly enable"),
        );
    }
    if n == 0 {
        t.item(
            w,
            Kind::Warn,
            "slots",
            &format!("none in {}", cx.paths.slots_conf),
        );
    } else {
        t.item(
            w,
            Kind::Ok,
            "slots",
            &format!("{n} in {}", cx.paths.slots_conf),
        );
    }

    let hook_dir = c.get("HOOK_DIR");
    let hooks = fs::read_dir(hook_dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter_map(|e| fs::symlink_metadata(e.path()).ok())
                .filter(|m| m.is_file() && m.permissions().mode() & 0o100 != 0)
                .count()
        })
        .unwrap_or(0);
    if hooks > 0 {
        t.item(w, Kind::Ok, "hooks", &format!("{hooks} in {hook_dir}"));
    }

    for id in cx.pve.backup_jobs_all() {
        if !id.is_empty() {
            t.item(
                w,
                Kind::Warn,
                "backup",
                &format!(
                    "job {id} backs up every VM: exclude {}-{} there",
                    c.get("VMID_MIN"),
                    c.get("VMID_MAX")
                ),
            );
        }
    }

    let _ = writeln!(w);
    let z = out.reset();
    if t.bad > 0 {
        let _ = writeln!(w, "{}{} problem(s) to fix.{z}", out.red(), t.bad);
        Ok(1)
    } else if t.warn > 0 {
        let _ = writeln!(w, "{}Ready, with {} warning(s).{z}", out.yel(), t.warn);
        Ok(0)
    } else {
        let _ = writeln!(w, "{}All good.{z}", out.grn());
        Ok(0)
    }
}
