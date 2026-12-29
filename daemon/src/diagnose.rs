//! Rule engine: facts in, findings out. Pure: performs no I/O.

use crate::model::{
    Command, Confidence, Container, DiskKind, DockerUsage, Facts, Finding, HostPath, Mount, Risk,
    Severity, Storage,
};
use std::collections::BTreeMap;
use std::path::Path;

const MB: u64 = 1_000_000;
const GB: u64 = 1000 * MB;

/// Quote a string for POSIX sh. Refuse control characters, including newlines.
pub fn shell_quote(s: &str) -> Option<String> {
    (!s.chars().any(char::is_control)).then(|| format!("'{}'", s.replace('\'', "'\\''")))
}

fn size(n: u64) -> String {
    if n >= GB {
        format!("{:.2} GB", n as f64 / GB as f64)
    } else if n >= MB {
        format!("{:.1} MB", n as f64 / MB as f64)
    } else {
        format!("{n} bytes")
    }
}

fn command(text: &str, what: &str, risk: Risk) -> Command {
    Command {
        text: text.into(),
        what: what.into(),
        risk,
    }
}

fn finding(
    rule: &'static str,
    severity: Severity,
    container: Option<&Container>,
    bytes: u64,
    title: &str,
    detail: &str,
) -> Finding {
    Finding {
        rule,
        severity,
        confidence: Confidence::Confirmed,
        container: container.map(|c| c.name.clone()),
        title: title.into(),
        detail: detail.into(),
        evidence: Vec::new(),
        fix: Vec::new(),
        commands: Vec::new(),
        bytes,
    }
}

fn inspect(f: &mut Finding, c: &Container) {
    if let Some(name) = shell_quote(&c.name) {
        f.commands.push(command(
            &format!("docker container inspect --format '{{{{json .Mounts}}}}' -- {name}"),
            "Show the paths mapped into this container.",
            Risk::ReadOnly,
        ));
    }
}

fn check_path(f: &mut Finding, path: &str) {
    if let Some(arg) = shell_quote(path) {
        f.commands.push(command(
            &format!("ls -ld -- {arg}"),
            "Check the path and its owner. This may wake a disk.",
            Risk::ReadOnly,
        ));
    }
}

fn benign(path: &str) -> bool {
    [
        "/etc/localtime",
        "/dev",
        "/var/run/docker.sock",
        "/proc",
        "/sys",
        "/lib/modules",
        "/run",
    ]
    .iter()
    .any(|p| Path::new(path).starts_with(p))
}

/// One path contains the other. Images often keep their own files next to a mapped folder
/// (`/app` beside `/app/config`), so this alone is weak evidence.
fn nested(a: &str, b: &str) -> bool {
    Path::new(a).starts_with(b) || Path::new(b).starts_with(a)
}

/// Top folders every Linux image has. `/usr` is not a misspelling of `/user`.
fn standard_folder(path: &str) -> bool {
    matches!(
        path.strip_prefix('/'),
        Some(
            "bin"
                | "etc"
                | "home"
                | "lib"
                | "lib64"
                | "opt"
                | "root"
                | "sbin"
                | "srv"
                | "tmp"
                | "usr"
                | "var"
        )
    )
}

/// The two paths look like spellings of the same folder.
fn misspelled(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_end_matches('/'), b.trim_end_matches('/'));
    if a.is_empty() || b.is_empty() || nested(a, b) {
        return false;
    }
    // A grouped layer entry may be one level deeper than the intended mount.
    let depth = b.matches('/').count();
    let a = a.match_indices('/').nth(depth).map_or(a, |(i, _)| &a[..i]);
    if standard_folder(a) {
        return false;
    }
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    if a == b {
        return true;
    }
    // Compare sibling names only. Two edits in a short name are usually unrelated.
    let (Some((da, a)), Some((db, b))) = (a.rsplit_once('/'), b.rsplit_once('/')) else {
        return false;
    };
    if da != db || a.len() > 255 || b.len() > 255 {
        return false;
    }
    if a.strip_suffix('s') == Some(b) || b.strip_suffix('s') == Some(a) {
        return true;
    }
    let b: Vec<_> = b.chars().collect();
    let short = a.chars().count().min(b.len());
    if short < 3 {
        return false;
    }
    let limit = if short < 5 { 1 } else { 2 };
    let mut row: Vec<_> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, &y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (above.min(row[j]) + 1).min(diag + usize::from(x != y));
            diag = above;
        }
        if row.iter().all(|&n| n > limit) {
            return false;
        }
    }
    row[b.len()] <= limit
}

fn layer_findings(facts: &Facts, c: &Container, out: &mut Vec<Finding>) {
    let entries = facts.layers.get(&c.id).map_or(&[][..], Vec::as_slice);
    let bytes = c.layer_bytes.unwrap_or_default();
    if bytes > GB {
        let severity = if facts.docker_is_image && bytes > 5 * GB {
            Severity::Critical
        } else {
            Severity::Warning
        };
        let mut f = finding("layer-large", severity, Some(c), bytes, "Large files inside the container",
            "Files stored inside the container use Docker space and can disappear when the container is recreated.");
        f.evidence.push(format!(
            "{} has added {} to its image.",
            c.name,
            size(bytes)
        ));
        f.fix.push(format!("In Docker, open {} > WebUI and check where the app saves its files. Back up anything you need before editing the container.", c.name));
        if let Some(entry) = entries.iter().find(|e| {
            e.bytes.is_some_and(|b| b > 0)
                && !benign(&e.path)
                && !c
                    .mounts
                    .iter()
                    .any(|m| Path::new(&e.path).starts_with(&m.target))
        }) {
            let path = &entry.path;
            let host = format!("/mnt/user/appdata/{}{}", c.name, path);
            f.evidence.push(format!(
                "{} in {path}",
                size(entry.bytes.unwrap_or_default())
            ));
            f.fix.push(format!("If {path} contains app data, stop {}. In Docker > {} > Edit > Add another Path, choose Path, set Container Path to {path} and Host Path to {host}. Restore the saved files there before starting the app.", c.name, c.name));
            f.fix.push("Only map data directories. Covering application files with an empty folder can prevent startup.".into());
        } else {
            f.fix.push(format!("In Docker > {} > Edit, map the app's data folder to a folder under /mnt/user/appdata/{} and select Apply.", c.name, c.name));
        }
        if let Some(name) = shell_quote(&c.name) {
            f.commands.push(command(
                &format!("docker diff -- {name}"),
                "List files changed inside this container.",
                Risk::ReadOnly,
            ));
        }
        out.push(f);
    }
    for entry in entries {
        let path = &entry.path;
        if entry.bytes == Some(0)
            || benign(path)
            || c.mounts
                .iter()
                .any(|m| Path::new(&m.target) == Path::new(path))
        {
            continue;
        }
        let mut mounts = c.mounts.iter().filter(|m| {
            m.kind == "bind"
                && m.writable
                && !m.source.is_empty()
                && !benign(&m.source)
                && !benign(&m.target)
        });
        let typo = mounts.clone().find(|m| misspelled(path, &m.target));
        let large = entry.bytes.is_some_and(|n| n >= 100 * MB);
        let Some(m) = typo.or_else(|| mounts.find(|m| large && nested(path, &m.target))) else {
            continue;
        };
        let mut f = finding("path-near-miss", Severity::Warning, Some(c), entry.bytes.unwrap_or_default(),
            "Files beside a mapped folder", "Two similar paths lead to different places. The app may be saving files inside Docker instead of the intended share.");
        if typo.is_none() {
            f.confidence = Confidence::Suspected;
        }
        if let Some(n) = entry.bytes {
            f.evidence
                .push(format!("{} inside the container at {path}", size(n)));
        } else {
            f.confidence = Confidence::Suspected;
            f.evidence.push(format!(
                "Docker reports changes at {path}. The size is unknown."
            ));
        }
        f.evidence
            .push(format!("{} maps to {}", m.target, m.source));
        f.fix.push(format!("In Docker > {} > WebUI, check the save location. Back up any files at {path} before changing settings.", c.name));
        f.fix.push(format!("If the files belong in {}, set the app's save path to {}. In Docker > {} > Edit, verify Container Path {} and Host Path {}. Check a new file before recreating the container.", m.source, m.target, c.name, m.target, m.source));
        inspect(&mut f, c);
        out.push(f);
    }
}

fn share_path<'a>(path: &'a str, storage: &Storage) -> Option<(&'a str, &'a str)> {
    let (root, rest) = path.strip_prefix("/mnt/")?.split_once('/')?;
    let share = rest.split('/').next()?;
    if share.is_empty() || matches!(share, "." | "..") {
        return None;
    }
    let disk = root
        .strip_prefix("disk")
        .is_some_and(|n| n.parse::<u32>().is_ok());
    (matches!(root, "user" | "user0") || disk || storage.disks.iter().any(|d| d.name == root))
        .then_some((root, share))
}

fn case_warning(container: Option<&Container>) -> Finding {
    finding(
        "share-case",
        Severity::Warning,
        container,
        0,
        "Share names differ only by capitalization",
        "Linux treats these spellings as different folders. Apps may create or read files in the wrong place.",
    )
}

fn case_finding(a: &str, b: &str) -> Finding {
    let mut f = case_warning(None);
    f.evidence.push(format!("/mnt/user/{a} and /mnt/user/{b}"));
    f.fix.push(format!("In Shares, open {a} and {b} and check which files belong in each. Back up both before consolidating anything."));
    f.fix.push(format!("In Docker > affected container > Edit, use the same spelling for every Host Path, for example /mnt/user/{a}. Select Apply after checking the files."));
    check_path(&mut f, &format!("/mnt/user/{a}"));
    check_path(&mut f, &format!("/mnt/user/{b}"));
    f
}

fn host_path_finding(location: HostPath, c: &Container, m: &Mount) -> Finding {
    let (source, target) = (&m.source, &m.target);
    let ram = location == HostPath::Ram;
    let severity = if ram && m.writable {
        Severity::Critical
    } else {
        Severity::Warning
    };
    let mut f = if ram {
        finding(
            "host-path-ram",
            severity,
            Some(c),
            0,
            "Host folder is in memory",
            "Unraid stores this folder in RAM. Files here can disappear at reboot and may use up memory.",
        )
    } else {
        finding(
            "host-path-missing",
            severity,
            Some(c),
            0,
            "Host folder is missing",
            "The mapped folder was absent when checked. A disk may be offline or the path may be misspelled.",
        )
    };
    f.evidence.push(format!(
        "{target} uses {source} ({})",
        if m.writable { "writable" } else { "read only" }
    ));
    let host = format!("/mnt/user/appdata/{}{}", c.name, target);
    f.fix.push(format!("In Main, verify that the intended disk or pool is mounted. Check {source} and back up any files before rebooting or editing."));
    f.fix.push(format!("In Docker > {} > Edit, find Container Path {target} and correct Host Path {source}. For app data, one option is {host}. Verify the contents first, then select Apply.", c.name));
    check_path(&mut f, source);
    f
}

fn mount_findings(facts: &Facts, c: &Container, out: &mut Vec<Finding>) {
    let mut paths = BTreeMap::<&str, (Option<&Mount>, Option<&Mount>)>::new();
    for m in &c.mounts {
        let (source, target) = (&m.source, &m.target);
        if m.kind != "bind" || source.is_empty() || benign(source) || benign(target) {
            continue;
        }
        if let Some(&location @ (HostPath::Ram | HostPath::Missing)) = facts.host_paths.get(source)
        {
            out.push(host_path_finding(location, c, m));
        }
        let Some((root, share)) = share_path(source, facts.storage) else {
            continue;
        };
        if !facts.storage.shares.iter().any(|s| s.name == share) {
            if let Some(s) = facts
                .storage
                .shares
                .iter()
                .find(|s| s.name.to_lowercase() == share.to_lowercase())
            {
                let mut f = case_warning(Some(c));
                let corrected = source.replacen(
                    &format!("/mnt/{root}/{share}"),
                    &format!("/mnt/{root}/{}", s.name),
                    1,
                );
                f.evidence = vec![format!("{target} uses {source}. Shares lists {}.", s.name)];
                f.fix = vec![format!("Open Shares > {} and check the files at {corrected}. Back up anything already at {source}.", s.name),
                    format!("In Docker > {} > Edit, keep Container Path {target}, change Host Path to {corrected} if it is the intended folder, then select Apply.", c.name)];
                check_path(&mut f, &corrected);
                out.push(f);
            }
        }
        let pair = paths.entry(share).or_default();
        if matches!(root, "user" | "user0") {
            pair.0 = Some(m);
        } else {
            pair.1 = Some(m);
        }
    }
    for (share, (user, direct)) in paths {
        let (Some(user), Some(direct)) = (user, direct) else {
            continue;
        };
        let mut f = finding("mixed-disk-user", Severity::Warning, Some(c), 0, "One share is mapped two ways",
            "Both paths can point to the same file. Copying between them can overwrite the original and cause data loss.");
        f.evidence = vec![
            format!("{} maps to {}", user.target, user.source),
            format!("{} maps to {}", direct.target, direct.source),
        ];
        let suffix = direct
            .source
            .strip_prefix("/mnt/")
            .and_then(|s| s.split_once('/'))
            .map_or(share, |(_, s)| s);
        f.fix = vec![format!("Stop transfers in {}. Never copy files between these two views of {share}.", c.name),
            format!("In Docker > {} > Edit, find Container Path {}. Verify the files through Shares > {share}, then set Host Path to /mnt/user/{suffix} and select Apply.", c.name, direct.target)];
        inspect(&mut f, c);
        out.push(f);
    }
}

fn writers(facts: &Facts, c: &Container, out: &mut Vec<Finding>) {
    let logs = facts.log_bytes.get(&c.id).copied().unwrap_or_default();
    if logs > 200 * MB {
        let mut f = finding("logs-large", Severity::Warning, Some(c), logs, "Container log is growing large",
            "Repeated messages can fill Docker storage. A size limit keeps old messages from taking all the space.");
        f.evidence
            .push(format!("{} has {} of logs.", c.name, size(logs)));
        f.fix = vec![format!("In Docker > {} > Logs, check for repeated errors. Save any logs you need.", c.name),
            "Open Settings > Docker > Advanced View. Enable log rotation, set the maximum size to 50 MB and keep 1 file. Apply during downtime.".into(),
            format!("Alternatively, in Docker > {} > Edit > Advanced View, add --log-opt max-size=50m --log-opt max-file=1 to Extra Parameters and select Apply. This recreates the container.", c.name)];
        if let Some(name) = shell_quote(&c.name) {
            f.commands.push(command(
                &format!("docker logs --tail 100 -- {name}"),
                "Read the latest 100 log lines.",
                Risk::ReadOnly,
            ));
        }
        out.push(f);
    }
    let writes = facts.day_io.get(&c.id).map_or(0, |x| x.docker.write);
    if writes > 5 * GB {
        let mut f = finding("layer-writer", Severity::Warning, Some(c), writes, "Heavy writes to Docker storage",
            "This counts write traffic, including rewrites. Temporary files or logs may be responsible.");
        f.confidence = Confidence::Suspected;
        f.evidence.push(format!(
            "{} wrote {} to Docker storage in the last 24 hours.",
            c.name,
            size(writes)
        ));
        f.fix = vec![format!("In Docker > {} > WebUI, check the app's temporary and download folders.", c.name),
            format!("In Docker > {} > Edit, verify that the active save folder has a Path mapping. For a cache you could map Container Path /cache to Host Path /mnt/user/appdata/{}/cache, then configure the app to use /cache.", c.name, c.name)];
        inspect(&mut f, c);
        out.push(f);
    }
}

fn sum(values: impl Iterator<Item = u64>) -> u64 {
    values.fold(0, u64::saturating_add)
}

fn df(f: &mut Finding) {
    f.commands.push(command(
        "docker system df -v",
        "Show Docker's detailed space report.",
        Risk::ReadOnly,
    ));
}

fn fullness(facts: &Facts, out: &mut Vec<Finding>) {
    let Some((total, free)) = facts.docker_fs else {
        return;
    };
    let used = total.saturating_sub(free);
    if !facts.docker_is_image || u128::from(used) * 100 <= u128::from(total) * 75 {
        return;
    }
    let severity = if u128::from(used) * 100 > u128::from(total) * 90 {
        Severity::Critical
    } else {
        Severity::Warning
    };
    let mut f = finding(
        "docker-img-full",
        severity,
        None,
        used,
        "Docker image is nearly full",
        "Docker can stop starting apps or saving changes when its image runs out of room.",
    );
    f.evidence.push(format!(
        "{:.1}% used, {} of {}. {} free.",
        used as f64 * 100.0 / total as f64,
        size(used),
        size(total),
        size(free)
    ));
    if let Some(u) = facts.usage {
        f.evidence.push(format!(
            "Images {}, volumes {}, build cache {}. Some space may be shared.",
            size(u.layers_bytes),
            size(sum(u.volumes.iter().map(|v| v.bytes))),
            size(u.build_cache_bytes)
        ));
    }
    let layers = sum(facts.containers.iter().filter_map(|c| c.layer_bytes));
    let logs = sum(facts.log_bytes.values().copied());
    f.evidence.push(format!(
        "Known writable layers {}, known logs {}.",
        size(layers),
        size(logs)
    ));
    f.fix = vec!["On this page, press Measure containers. Check the largest writable layers and logs, then correct their path mappings or enable log rotation.".into(),
        "If space is still tight, back up app data. In Settings > Docker, disable Docker and Apply, increase the Docker vDisk size if the host has space, then enable Docker and Apply.".into()];
    df(&mut f);
    out.push(f);
}

fn unused(usage: &DockerUsage, out: &mut Vec<Finding>) {
    let images: Vec<_> = usage.images.iter().filter(|i| i.containers == 0).collect();
    if !images.is_empty() {
        let bytes = sum(images
            .iter()
            .map(|i| i.bytes.saturating_sub(i.shared_bytes)));
        let mut f = finding("unused-images", Severity::Info, None, bytes, "Images without containers",
            "No container currently uses these images. Shared layers may stay in use, and you may need to download an image again later.");
        f.evidence.push(format!(
            "{} images, {} excluding reported shared layers.",
            images.len(),
            size(bytes)
        ));
        f.evidence.extend(
            images
                .iter()
                .take(10)
                .map(|i| format!("{} ({})", i.tag, size(i.bytes))),
        );
        f.fix = vec!["In Docker > Advanced View, review orphan images and check whether you need them for a rollback.".into(),
            "Keep any image you might need. Only after review, the optional prune command removes dangling images. Tagged images stay in place.".into()];
        df(&mut f);
        f.commands.push(command(
            "docker image prune",
            "Delete dangling images after Docker asks for confirmation.",
            Risk::Deletes,
        ));
        out.push(f);
    }
    let volumes: Vec<_> = usage.volumes.iter().filter(|v| v.containers == 0).collect();
    if !volumes.is_empty() {
        let bytes = sum(volumes.iter().map(|v| v.bytes));
        let mut f = finding(
            "unused-volumes",
            Severity::Info,
            None,
            bytes,
            "Volumes without containers",
            "These folders can still contain databases or settings needed to restore an app.",
        );
        f.evidence.push(format!(
            "{} volumes, {} reported.",
            volumes.len(),
            size(bytes)
        ));
        f.evidence.extend(
            volumes
                .iter()
                .take(10)
                .map(|v| format!("{} ({})", v.name, size(v.bytes))),
        );
        f.fix = vec!["In Apps > Previous Apps, check which apps you plan to restore. Back up the volumes before changing any mappings.".into(),
            "In Docker > the restored app > Edit, review its paths against the original template before starting it.".into()];
        df(&mut f);
        out.push(f);
    }
    if usage.build_cache_bytes > 0 {
        let mut f = finding("build-cache", Severity::Info, None, usage.build_cache_bytes, "Space used for image builds",
            "Docker saves work from previous builds to speed up later ones. Some of this storage may still be in use.");
        f.evidence
            .push(format!("{} of build cache.", size(usage.build_cache_bytes)));
        f.fix = vec!["Open the Unraid Terminal and review the build cache section of the report. Check which builds still run on this server.".into(),
            "If builds are filling the image, schedule them on another machine or review capacity in Settings > Docker.".into()];
        df(&mut f);
        out.push(f);
    }
}

fn share_findings(facts: &Facts, out: &mut Vec<Finding>) {
    let mut names = BTreeMap::new();
    for s in &facts.storage.shares {
        if let Some(first) = names.insert(s.name.to_lowercase(), &s.name) {
            if first != &s.name {
                out.push(case_finding(first, &s.name));
            }
        }
    }
    for (share, disk, bytes) in facts.share_usage {
        if *bytes == 0 {
            continue;
        }
        let Some(d) = facts.storage.disks.iter().find(|d| d.name == *disk) else {
            continue;
        };
        let path = format!("/mnt/{disk}/{share}");
        let pool = d.kind == DiskKind::Pool;
        if !pool && share.eq_ignore_ascii_case("appdata") {
            let mut f = finding("appdata-on-array", Severity::Info, None, *bytes, "App data on the array",
                "Frequent small updates to app settings or databases can keep array disks spinning. A suitable pool can reduce those writes.");
            f.evidence.push(format!("{} at {path}", size(*bytes)));
            f.fix = vec![format!("If you have a protected pool with enough space, back up {share}. In Settings > Docker and Settings > VM Manager, disable the services and Apply."),
                format!("In Shares > {share}, set Primary storage to the pool, Secondary storage to Array and Mover action to Array → pool. Apply, then choose Main > Move Now. Verify the files before restarting services.")];
            check_path(&mut f, &path);
            out.push(f);
        }
        let Some(s) = facts.storage.shares.iter().find(|s| s.name == *share) else {
            continue;
        };
        let other_pool =
            pool && s.pool.as_ref().is_some_and(|p| p != disk) && s.pool2.as_ref() != Some(disk);
        let stranded = match s.use_cache.as_str() {
            "no" => pool,
            "only" => !pool || other_pool,
            "yes" | "prefer" => other_pool,
            _ => false,
        };
        if !stranded {
            continue;
        }
        let mut f = finding("share-stranded", Severity::Warning, None, *bytes, "Files outside the share's storage settings",
            "These files are on storage the share does not currently select. Mover may skip them until the settings include that location.");
        let selected = match s.use_cache.as_str() {
            "no" => "array only".into(),
            "only" => format!("{} only", s.pool.as_deref().unwrap_or("pool")),
            "yes" => format!("{} then array", s.pool.as_deref().unwrap_or("pool")),
            _ => format!("array then {}", s.pool.as_deref().unwrap_or("pool")),
        };
        f.evidence = vec![
            format!("{} at {path}", size(*bytes)),
            format!("{share} selects {selected}."),
        ];
        f.fix = vec![format!("Back up {share}. In Shares > {share}, review Primary and Secondary storage. Include the storage holding {path} if it belongs there."),
            "To move the files, include both locations and choose the intended Mover action. Apply, stop apps using the files, then choose Main > Move Now. Verify the result before changing the settings again.".into()];
        check_path(&mut f, &path);
        out.push(f);
    }
}

pub fn diagnose(facts: &Facts) -> Vec<Finding> {
    let mut out = Vec::new();
    for c in facts.containers {
        layer_findings(facts, c, &mut out);
        mount_findings(facts, c, &mut out);
        writers(facts, c, &mut out);
    }
    fullness(facts, &mut out);
    if let Some(usage) = facts.usage {
        unused(usage, &mut out);
    }
    share_findings(facts, &mut out);
    out.sort_by_key(|f| (f.severity, std::cmp::Reverse(f.bytes)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ContainerId, Disk, ImageUse, Io, IoByTarget, LayerEntry, Share, VolumeUse};
    use std::collections::HashMap;

    #[derive(Default)]
    struct Data {
        storage: Storage,
        containers: Vec<Container>,
        usage: DockerUsage,
        logs: HashMap<ContainerId, u64>,
        layers: HashMap<ContainerId, Vec<LayerEntry>>,
        hosts: HashMap<String, HostPath>,
        day: HashMap<ContainerId, IoByTarget>,
        shares: Vec<(String, String, u64)>,
    }

    impl Data {
        fn facts(&self) -> Facts<'_> {
            Facts {
                storage: &self.storage,
                containers: &self.containers,
                usage: Some(&self.usage),
                docker_fs: None,
                docker_is_image: true,
                log_bytes: &self.logs,
                layers: &self.layers,
                host_paths: &self.hosts,
                day_io: &self.day,
                share_usage: &self.shares,
            }
        }
    }

    fn container(mounts: Vec<Mount>) -> Container {
        Container {
            id: ContainerId::parse(&"a".repeat(64)).unwrap(),
            name: "app".into(),
            image: String::new(),
            image_id: String::new(),
            running: true,
            status: String::new(),
            mounts,
            layer_bytes: None,
        }
    }

    fn bind(source: &str, target: &str) -> Mount {
        Mount {
            kind: "bind".into(),
            source: source.into(),
            target: target.into(),
            writable: true,
        }
    }

    #[test]
    fn shell_quote_roundtrips_one_literal_or_rejects_controls() {
        let mut rng = crate::docker::seeded_bytes(99);
        assert_eq!(shell_quote("a'b").unwrap(), "'a'\\''b'");
        for n in 0..512 {
            let mut s: String = rng
                .by_ref()
                .take(n % 80)
                .map(|b| char::from(32 + b % 95))
                .collect();
            if n % 2 == 1 {
                s.push_str("'💿$(touch x)");
            }
            if n % 3 == 1 {
                s.push(char::from(rng.next().unwrap() % 32));
            }
            if n % 5 == 1 {
                s.push('\u{85}');
            }
            let Some(q) = shell_quote(&s) else {
                assert!(s.chars().any(char::is_control));
                continue;
            };
            assert!(!s.chars().any(char::is_control));
            // Decode only single-quoted spans and escaped apostrophes outside them.
            let mut rest = q.as_str();
            let mut decoded = String::new();
            while !rest.is_empty() {
                let (literal, tail) = rest.strip_prefix('\'').unwrap().split_once('\'').unwrap();
                decoded.push_str(literal);
                rest = tail;
                if !rest.is_empty() {
                    rest = rest.strip_prefix("\\'").unwrap();
                    decoded.push('\'');
                }
            }
            assert_eq!(decoded, s);
        }
    }

    #[test]
    fn near_miss_requires_evidence() {
        let mut data = Data::default();
        let c = container(vec![bind("/mnt/user/downloads", "/downloads")]);
        let id = c.id.clone();
        data.containers.push(c);
        assert!(diagnose(&data.facts()).is_empty());
        for path in [
            "/download",
            "/Downloads",
            "/downlaods",
            "/download/complete",
        ] {
            data.layers.insert(
                id.clone(),
                vec![LayerEntry {
                    path: path.into(),
                    bytes: Some(8),
                    files: 1,
                }],
            );
            let result = diagnose(&data.facts());
            assert_eq!(result[0].rule, "path-near-miss");
            assert_eq!(result[0].confidence, Confidence::Confirmed);
            assert!(result[0].fix.join(" ").contains("/mnt/user/downloads"));
        }
        data.layers.get_mut(&id).unwrap()[0].bytes = None;
        assert_eq!(diagnose(&data.facts())[0].confidence, Confidence::Suspected);
        for path in [
            "/downloads",
            "/downloads/incoming",
            "/data",
            "/var/run/docker.sock",
        ] {
            data.layers.insert(
                id.clone(),
                vec![LayerEntry {
                    path: path.into(),
                    bytes: Some(12),
                    files: 1,
                }],
            );
            assert!(diagnose(&data.facts()).is_empty());
        }
        // Large files next to a mapped folder are worth a look, but not proof.
        data.layers.get_mut(&id).unwrap()[0] = LayerEntry {
            path: "/downloads/incoming".into(),
            bytes: Some(200 * MB),
            files: 1,
        };
        assert_eq!(diagnose(&data.facts())[0].confidence, Confidence::Suspected);
        data.containers[0].mounts = vec![bind("/mnt/user/me", "/user")];
        data.layers.get_mut(&id).unwrap()[0].path = "/usr/lib".into();
        assert!(diagnose(&data.facts()).is_empty());
        // Inside a standard folder a misspelling still counts.
        data.containers[0].mounts = vec![bind("/mnt/user/dl", "/var/downloads")];
        data.layers.get_mut(&id).unwrap()[0].path = "/var/download".into();
        assert_eq!(diagnose(&data.facts())[0].rule, "path-near-miss");
    }

    #[test]
    fn ignore_system_paths_and_omit_unsafe_commands() {
        let mut data = Data::default();
        let mut mounts = Vec::new();
        for source in [
            "/etc/localtime",
            "/dev/dri",
            "/var/run/docker.sock",
            "/proc",
            "/sys/a",
            "/lib/modules",
            "/run/abc",
        ] {
            mounts.push(bind(source, "/foo"));
            data.hosts.insert(source.into(), HostPath::Ram);
        }
        mounts.extend([
            bind("/mnt/ghost/evil\nx", "/bad"),
            bind("/mnt/absent", "/missing"),
            bind("/mnt/disk1/Movies/hd", "/a"),
            bind("/mnt/user/Movies", "/b"),
            bind("/mnt/user/movies", "/c"),
        ]);
        data.hosts
            .insert("/mnt/ghost/evil\nx".into(), HostPath::Ram);
        data.hosts.insert("/mnt/absent".into(), HostPath::Missing);
        data.storage.shares.push(share("Movies", "yes"));
        data.containers.push(container(mounts));
        let result = diagnose(&data.facts());
        assert_eq!(result.len(), 4);
        assert_eq!(result[0].severity, Severity::Critical);
        assert_eq!(result[0].confidence, Confidence::Confirmed);
        assert!(result[0].commands.is_empty());
        for id in [
            "host-path-ram",
            "host-path-missing",
            "mixed-disk-user",
            "share-case",
        ] {
            assert!(result.iter().any(|f| f.rule == id));
        }
    }

    fn share(name: &str, mode: &str) -> Share {
        Share {
            name: name.into(),
            use_cache: mode.into(),
            pool: Some("fast".into()),
            pool2: None,
            exclusive: false,
        }
    }

    #[test]
    fn share_settings_allow_both_ends_of_mover() {
        let mut data = Data::default();
        for (name, kind) in [
            ("disk1", DiskKind::Array),
            ("fast", DiskKind::Pool),
            ("slow", DiskKind::Pool),
        ] {
            data.storage.disks.push(Disk {
                name: name.into(),
                kind,
                mount: format!("/mnt/{name}").into(),
                fs_type: String::new(),
                size: 0,
                free: 0,
                rotational: false,
                asleep: false,
                devices: vec![],
                identity: 0,
            });
        }
        for (mode, expected) in [("no", 2), ("only", 2), ("yes", 1), ("prefer", 1), ("", 0)] {
            data.storage.shares = vec![share("Media", mode)];
            data.shares = ["disk1", "fast", "slow"]
                .map(|d| ("Media".into(), d.into(), 10))
                .into();
            assert_eq!(diagnose(&data.facts()).len(), expected, "{mode}");
        }
        data.storage.shares.push(share("media", "prefer"));
        data.shares.push(("appdata".into(), "disk1".into(), 100));
        let result = diagnose(&data.facts());
        assert_eq!(result[0].rule, "share-case");
        assert_eq!(result[1].rule, "appdata-on-array");
    }

    #[test]
    fn strict_thresholds_order_and_command_risk() {
        let mut data = Data::default();
        let mut c = container(vec![]);
        c.layer_bytes = Some(GB);
        let id = c.id.clone();
        data.containers.push(c);
        data.logs.insert(id.clone(), 200 * MB);
        let mut facts = data.facts();
        facts.docker_fs = Some((100, 25));
        assert!(diagnose(&facts).is_empty());
        data.logs.insert(id.clone(), 200 * MB + 1);
        data.containers[0].layer_bytes = Some(6 * GB);
        data.day.insert(
            id,
            IoByTarget {
                docker: Io {
                    read: 0,
                    write: 7 * GB,
                },
                ..IoByTarget::default()
            },
        );
        data.usage.images.push(ImageUse {
            bytes: 40,
            ..ImageUse::default()
        });
        data.usage.volumes.push(VolumeUse {
            bytes: 30,
            ..VolumeUse::default()
        });
        data.usage.build_cache_bytes = 20;
        let mut facts = data.facts();
        facts.docker_fs = Some((10 * GB, GB - 1));
        let result = diagnose(&facts);
        assert_eq!(
            result.iter().map(|f| f.rule).collect::<Vec<_>>(),
            [
                "docker-img-full",
                "layer-large",
                "layer-writer",
                "logs-large",
                "unused-images",
                "unused-volumes",
                "build-cache"
            ]
        );
        for f in &result {
            assert!(!f.fix.is_empty() && !f.evidence.is_empty());
            for cmd in &f.commands {
                if cmd.risk == Risk::Deletes {
                    assert_eq!(cmd.text, "docker image prune");
                    assert_eq!(Some(cmd), f.commands.last());
                } else {
                    assert_eq!(cmd.risk, Risk::ReadOnly);
                }
            }
        }
        facts.docker_fs = Some((100, 10));
        assert_eq!(
            diagnose(&facts)
                .iter()
                .find(|f| f.rule == "docker-img-full")
                .unwrap()
                .severity,
            Severity::Warning
        );
        facts.docker_is_image = false;
        assert!(diagnose(&facts)
            .iter()
            .all(|f| f.severity != Severity::Critical && f.rule != "docker-img-full"));
    }
}
