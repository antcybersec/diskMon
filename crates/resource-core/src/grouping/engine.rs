use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::model::{GroupCategory, Pid, ProcessMetrics, ProcessSnapshot, WorkloadGroup};

/// The built-in rules, shipped inside the binary. Format and order are explained at the top
/// of the file.
const BUILTIN_RULES: &str = include_str!("builtin_rules.toml");

/// Longest project name shown in a group name such as "Next.js · shop".
const MAX_PROJECT_CHARS: usize = 40;
/// How many parents up to look for a group that adopts its children.
const MAX_ANCESTRY: usize = 32;

/// One `[[group]]` from a rules file. Matchers are stored lowercased.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupRule {
    pub key: String,
    pub name: String,
    pub category: GroupCategory,
    /// Part of the process name.
    #[serde(default)]
    pub names: Vec<String>,
    /// The whole process name, without `.exe`.
    #[serde(default)]
    pub exact_names: Vec<String>,
    /// Part of the executable's path.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Part of the command line; only checked for runtimes (see [`is_runtime`]).
    #[serde(default)]
    pub args: Vec<String>,
    /// One group per project folder.
    #[serde(default)]
    pub by_project: bool,
    /// Unrecognised descendants join this group.
    #[serde(default)]
    pub children: bool,
    /// Checked after app bundles, so a runtime shipped inside an app (Android Studio's
    /// Java, an app's bundled node) stays with that app.
    #[serde(default)]
    pub after_apps: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleFile {
    #[serde(default)]
    group: Vec<GroupRule>,
}

impl GroupRule {
    fn normalized(mut self) -> Result<Self, String> {
        if self.key.trim().is_empty() || self.name.trim().is_empty() {
            return Err("every [[group]] needs a key and a name".to_string());
        }
        for list in [&mut self.names, &mut self.exact_names, &mut self.paths, &mut self.args] {
            for needle in list.iter_mut() {
                *needle = needle.to_lowercase();
            }
            // An empty needle would match every process.
            list.retain(|n| !n.is_empty());
        }
        for name in &mut self.exact_names {
            if let Some(bare) = name.strip_suffix(".exe") {
                *name = bare.to_string();
            }
        }
        if self.names.is_empty() && self.exact_names.is_empty() && self.paths.is_empty() && self.args.is_empty() {
            return Err(format!(
                "group '{}' has nothing to match: add names, exact_names, paths or args",
                self.key
            ));
        }
        Ok(self)
    }

    fn matches(&self, name: &str, bare_name: &str, path: &str, args: Option<&str>) -> bool {
        self.names.iter().any(|n| name.contains(n.as_str()))
            || self.exact_names.iter().any(|n| bare_name == n)
            || self.paths.iter().any(|n| path.contains(n.as_str()))
            || args.is_some_and(|a| self.args.iter().any(|n| a.contains(n.as_str())))
    }
}

/// Parses a rules file (the `[[group]]` format of `builtin_rules.toml`).
pub fn parse_rules(text: &str) -> Result<Vec<GroupRule>, String> {
    let file: RuleFile = toml::from_str(text).map_err(|e| e.to_string())?;
    file.group.into_iter().map(GroupRule::normalized).collect()
}

/// Where the user's own rules live: `groups.toml` in diskMon's config folder.
pub fn user_rules_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("diskmon").join("groups.toml"))
}

/// Whether a process is a runtime, judged by its name or its executable's file name: a
/// program can rename itself (Next.js shows up as `next-server` on Linux).
pub fn is_runtime_process(process_name: &str, executable: Option<&Path>) -> bool {
    is_runtime(process_name) || executable.and_then(Path::file_name).is_some_and(|f| is_runtime(&f.to_string_lossy()))
}

/// Runtimes that run someone else's code, so their name says little about what they are
/// doing: rules may also match their command line. The macOS collector reads command
/// lines only for these.
pub fn is_runtime(process_name: &str) -> bool {
    let name = process_name.trim().to_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    matches!(name, "node" | "bun" | "deno" | "java" | "javaw" | "ruby" | "php") || name.starts_with("python")
}

pub struct GroupingEngine {
    rules: Vec<GroupRule>,
    home: Option<PathBuf>,
}

impl Default for GroupingEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Rule { adopts_children: bool },
    AppBundle,
    System,
    /// Nothing recognised it; grouped by its own name.
    Fallback,
}

struct Identity {
    key: String,
    name: String,
    category: GroupCategory,
    source: Source,
}

impl GroupingEngine {
    /// The built-in rules only.
    pub fn new() -> Self {
        Self::with_user_rules(Vec::new())
    }

    /// `user` rules are checked before the built-in ones, so they can override them.
    pub fn with_user_rules(user: Vec<GroupRule>) -> Self {
        let mut rules = user;
        rules.extend(parse_rules(BUILTIN_RULES).expect("built-in grouping rules are valid"));
        Self { rules, home: dirs::home_dir() }
    }

    /// The built-in rules plus the user's `groups.toml`, if there is one. A file that can't
    /// be read or parsed is skipped, and the returned message says why.
    pub fn load() -> (Self, Option<String>) {
        let Some(path) = user_rules_path() else {
            return (Self::new(), None);
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => match parse_rules(&text) {
                Ok(user) => (Self::with_user_rules(user), None),
                Err(e) => (Self::new(), Some(format!("Ignored {}: {e}", path.display()))),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Self::new(), None),
            Err(e) => (Self::new(), Some(format!("Couldn't read {}: {e}", path.display()))),
        }
    }

    pub fn rules(&self) -> &[GroupRule] {
        &self.rules
    }

    /// Group raw process snapshots into logical workload groups based on executable signatures,
    /// app bundle membership, well-known process names and command lines, and the project
    /// a dev tool works on.
    pub fn classify(&self, processes: &HashMap<Pid, ProcessSnapshot>) -> Vec<WorkloadGroup> {
        let identities: HashMap<Pid, Identity> = processes.iter().map(|(pid, p)| (*pid, self.identify(p))).collect();
        let mut groups: HashMap<&str, WorkloadGroup> = HashMap::new();

        for (pid, proc_snap) in processes {
            let mut identity = &identities[pid];
            if identity.source == Source::Fallback {
                identity = adopting_ancestor(proc_snap, processes, &identities).unwrap_or(identity);
            }

            let entry = groups.entry(identity.key.as_str()).or_insert_with(|| WorkloadGroup {
                id: identity.key.clone(),
                name: identity.name.clone(),
                category: identity.category.clone(),
                root_pid: *pid,
                member_pids: Vec::new(),
                aggregated_metrics: ProcessMetrics::default(),
            });

            entry.member_pids.push(*pid);
            // The lowest PID is usually the parent process of the group.
            entry.root_pid = entry.root_pid.min(*pid);

            // Aggregate metrics across member processes
            let m = &proc_snap.metrics;
            entry.aggregated_metrics.phys_footprint += m.phys_footprint;
            entry.aggregated_metrics.rss += m.rss;
            entry.aggregated_metrics.virtual_size += m.virtual_size;
            entry.aggregated_metrics.compressed += m.compressed;
            entry.aggregated_metrics.cpu_usage_pct += m.cpu_usage_pct;
            entry.aggregated_metrics.user_time_ns += m.user_time_ns;
            entry.aggregated_metrics.system_time_ns += m.system_time_ns;
            entry.aggregated_metrics.disk_read_bytes += m.disk_read_bytes;
            entry.aggregated_metrics.disk_write_bytes += m.disk_write_bytes;
            entry.aggregated_metrics.thread_count += m.thread_count;
        }

        let mut result: Vec<WorkloadGroup> = groups.into_values().collect();
        // Sort by physical memory footprint descending
        result.sort_by_key(|w| std::cmp::Reverse(w.aggregated_metrics.phys_footprint));
        result
    }

    fn identify(&self, proc_snap: &ProcessSnapshot) -> Identity {
        let name_lower = proc_snap.info.name.to_lowercase();
        let bare_name = name_lower.strip_suffix(".exe").unwrap_or(&name_lower);
        let path_lower = proc_snap
            .info
            .executable_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let runtime = is_runtime_process(bare_name, proc_snap.info.executable_path.as_deref());
        let args_lower = (runtime && !proc_snap.info.command_line.is_empty())
            .then(|| proc_snap.info.command_line.join(" ").to_lowercase());
        let first_match = |after_apps: bool| {
            self.rules.iter().filter(|r| r.after_apps == after_apps).find(|r| {
                r.matches(&name_lower, bare_name, &path_lower, args_lower.as_deref())
            })
        };

        if let Some(rule) = first_match(false) {
            return self.rule_identity(rule, proc_snap);
        }

        let is_system = is_system_process(proc_snap, &path_lower);

        // Helpers live inside their app's bundle, so group by the outermost `.app`,
        // or by the Snap / `/opt` package directory on Linux.
        if !is_system {
            if let Some(path) = proc_snap.info.executable_path.as_deref() {
                if let Some(app) = outermost_app_bundle(path).or_else(|| linux_package_dir(path)) {
                    return Identity {
                        key: format!("app:{}", app.to_lowercase()),
                        name: app,
                        category: GroupCategory::UserApplication,
                        source: Source::AppBundle,
                    };
                }
            }
        }

        if let Some(rule) = first_match(true) {
            return self.rule_identity(rule, proc_snap);
        }

        if is_system {
            let name = if cfg!(windows) {
                "Windows System Processes"
            } else if cfg!(target_os = "linux") {
                "Linux System Services"
            } else {
                "macOS System Daemons"
            };
            return Identity {
                key: "system_daemons".to_string(),
                name: name.to_string(),
                category: GroupCategory::SystemDaemon,
                source: Source::System,
            };
        }

        // Prefixed so a process that happens to be named after a rule key ("codex") doesn't
        // merge into that rule's group.
        let raw = proc_snap.info.name.trim().to_string();
        Identity { key: format!("proc:{raw}"), name: raw, category: GroupCategory::UserApplication, source: Source::Fallback }
    }

    fn rule_identity(&self, rule: &GroupRule, proc_snap: &ProcessSnapshot) -> Identity {
        let project = if rule.by_project { self.project_name(proc_snap) } else { None };
        let (key, name) = match project {
            Some(project) => (format!("{}:{}", rule.key, project.to_lowercase()), format!("{} · {}", rule.name, project)),
            None => (rule.key.clone(), rule.name.clone()),
        };
        Identity { key, name, category: rule.category.clone(), source: Source::Rule { adopts_children: rule.children } }
    }

    /// The project a process works on: its working folder, or else the folder holding the
    /// `node_modules` it runs from. Never the home folder, a drive root or a global install.
    fn project_name(&self, proc_snap: &ProcessSnapshot) -> Option<String> {
        let from_cwd = proc_snap
            .info
            .working_directory
            .as_deref()
            .filter(|dir| dir.parent().is_some() && self.home.as_deref() != Some(*dir))
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned());
        let name = from_cwd.or_else(|| proc_snap.info.command_line.iter().find_map(|arg| project_from_node_modules(arg)))?;
        Some(name.chars().take(MAX_PROJECT_CHARS).collect())
    }
}

/// An unrecognised process joins the nearest ancestor whose rule adopts children, looking
/// up through other unrecognised processes only (Claude Code → zsh → rg).
fn adopting_ancestor<'a>(
    proc_snap: &ProcessSnapshot,
    processes: &HashMap<Pid, ProcessSnapshot>,
    identities: &'a HashMap<Pid, Identity>,
) -> Option<&'a Identity> {
    let mut pid = proc_snap.info.ppid;
    for _ in 0..MAX_ANCESTRY {
        // PID 0 and 1 are the kernel and launchd/init/System, never a group's parent.
        if pid <= 1 {
            return None;
        }
        let identity = identities.get(&pid)?;
        match identity.source {
            Source::Rule { adopts_children: true } => return Some(identity),
            Source::Fallback => pid = processes.get(&pid)?.info.ppid,
            _ => return None,
        }
    }
    None
}

/// `/Users/me/shop/node_modules/.bin/next` → `shop`. Global installs (`/usr/local/lib`,
/// `~/.npm/_npx/…`, `~/.nvm/…`, `AppData`) aren't projects.
fn project_from_node_modules(arg: &str) -> Option<String> {
    let cut = arg.find("/node_modules/").or_else(|| arg.find("\\node_modules\\"))?;
    let dir = &arg[..cut];
    let parts: Vec<&str> = dir.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    let global = parts.iter().any(|p| p.starts_with('.') || p.eq_ignore_ascii_case("appdata"));
    let name = parts.last()?;
    // `--require=/x/shop` → the argument's flag isn't part of the folder name.
    let name = name.rsplit('=').next().unwrap_or(name);
    (!global && !name.is_empty() && name != "lib").then(|| name.to_string())
}

/// Most distributions give regular users UIDs from 1000 up; lower UIDs are system accounts.
const LINUX_FIRST_USER_UID: u32 = 1000;

/// OS-owned processes: system paths, and on Linux root daemons and kernel threads,
/// whose executable path a normal user often can't read.
fn is_system_process(proc_snap: &ProcessSnapshot, path_lower: &str) -> bool {
    const MACOS: &[&str] = &["/system/library", "/usr/libexec", "/usr/sbin", "/usr/bin", "/sbin", "/library/apple"];
    // On Linux, /usr/bin is where ordinary apps live, so it doesn't count as "system".
    const LINUX: &[&str] = &["/usr/lib/systemd", "/lib/systemd", "/usr/libexec", "/usr/sbin", "/sbin", "/usr/lib/polkit"];
    const WINDOWS: &[&str] = &["c:\\windows\\"];

    let prefixes = if cfg!(windows) {
        WINDOWS
    } else if cfg!(target_os = "linux") {
        LINUX
    } else {
        MACOS
    };
    if prefixes.iter().any(|p| path_lower.starts_with(p)) {
        return true;
    }

    // Linux kernel threads are children of kthreadd (PID 2). Daemons running as root or a
    // system account (UID below 1000, e.g. systemd-resolve, messagebus) hide their path.
    cfg!(target_os = "linux")
        && proc_snap.info.executable_path.is_none()
        && (proc_snap.info.pid == 2 || proc_snap.info.ppid == 2 || proc_snap.info.user_id < LINUX_FIRST_USER_UID)
}

/// `/snap/spotify/123/usr/bin/spotify` → `spotify`; `/opt/zoom/zoom` → `zoom`.
fn linux_package_dir(path: &std::path::Path) -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let mut parts = path.components().map(|c| c.as_os_str().to_string_lossy().into_owned());
    parts.next(); // root
    match parts.next()?.as_str() {
        "snap" | "opt" => parts.next().filter(|n| !n.is_empty()),
        _ => None,
    }
}

/// `/Applications/WhatsApp.app/Contents/Frameworks/Helper.app/...` → `WhatsApp`.
fn outermost_app_bundle(path: &std::path::Path) -> Option<String> {
    path.components().find_map(|c| {
        let s = c.as_os_str().to_string_lossy();
        s.strip_suffix(".app").filter(|n| !n.is_empty()).map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ProcessInfo, ProcessSnapshot};
    use std::collections::HashSet;
    use std::path::PathBuf;

    fn proc(pid: Pid, name: &str, path: &str, footprint: u64) -> (Pid, ProcessSnapshot) {
        let info = ProcessInfo {
            pid,
            ppid: 1,
            name: name.to_string(),
            executable_path: Some(PathBuf::from(path)),
            command_line: Vec::new(),
            working_directory: None,
            user_id: 501,
            start_time: None,
        };
        let metrics = ProcessMetrics { phys_footprint: footprint, ..Default::default() };
        (pid, ProcessSnapshot { info, metrics })
    }

    /// A process with a parent, command line and working folder.
    fn dev(pid: Pid, ppid: Pid, name: &str, path: &str, args: &[&str], cwd: Option<&str>) -> (Pid, ProcessSnapshot) {
        let (pid, mut p) = proc(pid, name, path, 100);
        p.info.ppid = ppid;
        p.info.command_line = args.iter().map(|a| a.to_string()).collect();
        p.info.working_directory = cwd.map(PathBuf::from);
        (pid, p)
    }

    fn group_of(groups: &[WorkloadGroup], pid: Pid) -> &str {
        groups.iter().find(|g| g.member_pids.contains(&pid)).map(|g| g.name.as_str()).unwrap_or("<none>")
    }

    #[test]
    fn helpers_join_their_app_bundle() {
        let processes = HashMap::from([
            proc(10, "WhatsApp", "/Applications/WhatsApp.app/Contents/MacOS/WhatsApp", 100),
            proc(11, "WhatsApp Helper", "/Applications/WhatsApp.app/Contents/Frameworks/WhatsApp Helper.app/Contents/MacOS/WhatsApp Helper", 50),
        ]);
        let groups = GroupingEngine::new().classify(&processes);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "WhatsApp");
        assert_eq!(groups[0].member_pids.len(), 2);
        assert_eq!(groups[0].aggregated_metrics.phys_footprint, 150);
        assert_eq!(groups[0].root_pid, 10);
    }

    #[test]
    fn known_apps_win_over_bundle_names_and_sort_by_footprint() {
        let processes = HashMap::from([
            proc(20, "Xcode", "/Applications/Xcode.app/Contents/MacOS/Xcode", 10),
            proc(21, "Brave Browser Helper (Renderer)", "/Applications/Brave Browser.app/Contents/Frameworks/x", 500),
            proc(22, "launchd", "/sbin/launchd", 5),
        ]);
        let groups = GroupingEngine::new().classify(&processes);
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names[0], "Brave Browser");
        assert!(names.contains(&"Xcode"), "Xcode must not be matched as VS Code: {names:?}");
        assert!(groups.iter().any(|g| g.category == GroupCategory::SystemDaemon));
    }

    #[test]
    fn built_in_rules_parse_with_unique_keys() {
        let engine = GroupingEngine::new();
        assert!(engine.rules().len() >= 40);
        let keys: HashSet<&str> = engine.rules().iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys.len(), engine.rules().len(), "duplicate key in builtin_rules.toml");
    }

    #[test]
    fn ai_agents_are_recognised_and_split_by_project() {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/Users/me"));
        let home = home.to_str().unwrap();
        let processes = HashMap::from([
            // Native Claude Code: the process is named after its version number.
            dev(100, 1, "2.1.346", "/Users/me/.local/share/claude/versions/2.1.346", &[], Some("/Users/me/work/diskMon")),
            dev(101, 1, "2.1.346", "/Users/me/.local/share/claude/versions/2.1.346", &[], Some(home)),
            // npm-installed Claude Code runs under node.
            dev(102, 1, "node", "/opt/homebrew/bin/node", &["node", "/opt/homebrew/lib/node_modules/@anthropic-ai/claude-code/cli.js"], Some("/Users/me/work/shop")),
            dev(103, 1, "codex", "/opt/homebrew/lib/node_modules/@openai/codex/vendor/aarch64-apple-darwin/codex/codex", &[], Some("/Users/me/work/shop")),
            // The desktop apps stay grouped by their bundle.
            proc(104, "Claude", "/Applications/Claude.app/Contents/MacOS/Claude", 100),
            proc(106, "code-oss", "/usr/share/code-oss/code-oss", 100),
            proc(107, "diskmon-notes", "/opt/homebrew/bin/diskmon-notes", 100),
            proc(105, "Code Helper (Renderer)", "/Applications/Visual Studio Code.app/Contents/Frameworks/Code Helper (Renderer).app/Contents/MacOS/Code Helper (Renderer)", 100),
        ]);
        let groups = GroupingEngine::new().classify(&processes);
        assert_eq!(group_of(&groups, 100), "Claude Code · diskMon");
        assert_eq!(group_of(&groups, 101), "Claude Code", "the home folder isn't a project");
        assert_eq!(group_of(&groups, 102), "Claude Code · shop");
        assert_eq!(group_of(&groups, 103), "Codex · shop", "codex must not be matched as VS Code");
        assert_eq!(group_of(&groups, 104), "Claude");
        assert_eq!(group_of(&groups, 105), "VS Code IDE");
        assert_eq!(group_of(&groups, 106), "VS Code IDE");
        assert_eq!(group_of(&groups, 107), "diskmon-notes", "only diskMon's own binaries join the diskMon group");
        let claude = groups.iter().find(|g| g.name == "Claude Code · diskMon").unwrap();
        assert_eq!(claude.category, GroupCategory::AiTool);
    }

    #[test]
    fn dev_servers_and_mcp_servers_are_told_apart() {
        let processes = HashMap::from([
            dev(200, 1, "node", "/usr/local/bin/node", &["node", "/Users/me/shop/node_modules/.bin/next", "dev"], None),
            dev(201, 1, "node", "/usr/local/bin/node", &["node", "/Users/me/my-mcp-app/node_modules/vite/bin/vite.js"], Some("/Users/me/my-mcp-app")),
            dev(202, 1, "node", "/usr/local/bin/node", &["node", "/Users/me/.npm/_npx/705d/node_modules/.bin/mcp-remote", "https://example.com/mcp", "--header", "X-Api-Key: SECRET"], Some("/")),
            dev(203, 1, "node", "/usr/local/bin/node", &["node", "server.js"], Some("/Users/me/api")),
            dev(204, 1, "node", "/usr/local/bin/node", &["node", "server.js"], Some("/")),
            dev(205, 1, "python3.12", "/usr/local/bin/python3.12", &["python3", "-m", "mcp_server_fetch"], None),
        ]);
        let groups = GroupingEngine::new().classify(&processes);
        assert_eq!(group_of(&groups, 200), "Next.js · shop");
        assert_eq!(group_of(&groups, 201), "Vite · my-mcp-app");
        assert_eq!(group_of(&groups, 202), "MCP Servers");
        assert_eq!(group_of(&groups, 203), "Node.js · api");
        assert_eq!(group_of(&groups, 204), "Node.js");
        assert_eq!(group_of(&groups, 205), "MCP Servers");
        assert!(groups.iter().all(|g| !g.name.contains("SECRET") && !g.id.contains("secret")));
    }

    #[test]
    fn jvm_and_wsl_workloads() {
        let processes = HashMap::from([
            dev(300, 1, "java", "/opt/jdk/bin/java", &["java", "-cp", "gradle-launcher.jar", "org.gradle.launcher.daemon.bootstrap.GradleDaemon"], None),
            dev(301, 1, "java", "/opt/jdk/bin/java", &["java", "-jar", "app.jar"], None),
            proc(302, "vmmemWSL", "", 4096),
            proc(303, "wsl.exe", "C:\\Program Files\\WSL\\wsl.exe", 10),
        ]);
        let groups = GroupingEngine::new().classify(&processes);
        assert_eq!(group_of(&groups, 300), "Gradle");
        assert_eq!(group_of(&groups, 301), "Java (JVM)");
        assert_eq!(group_of(&groups, 302), "WSL");
        assert_eq!(group_of(&groups, 303), "WSL");
    }

    #[test]
    fn command_lines_are_only_matched_for_runtimes() {
        // `vim docker-compose.yml` is not Docker, and `java` is not JavaScript.
        let processes = HashMap::from([
            dev(400, 1, "vim", "/opt/homebrew/bin/vim", &["vim", "docker-compose.yml"], None),
            proc(401, "javascript-thing", "/opt/homebrew/bin/javascript-thing", 10),
        ]);
        let groups = GroupingEngine::new().classify(&processes);
        assert_eq!(group_of(&groups, 400), "vim");
        assert_eq!(group_of(&groups, 401), "javascript-thing");
    }

    #[test]
    fn unrecognised_children_join_an_adopting_parent_only() {
        let processes = HashMap::from([
            dev(500, 1, "node", "/usr/local/bin/node", &["node", "/Users/me/shop/node_modules/.bin/vite"], Some("/Users/me/shop")),
            dev(501, 500, "esbuild", "/Users/me/shop/node_modules/@esbuild/darwin-arm64/bin/esbuild", &[], None),
            // Claude Code → zsh → rg: both join the session.
            dev(502, 1, "2.1.346", "/Users/me/.local/share/claude/versions/2.1.346", &[], Some("/Users/me/work/diskMon")),
            dev(503, 502, "zsh", "/bin/zsh", &[], None),
            dev(504, 503, "rg", "/opt/homebrew/bin/rg", &[], None),
            // A Terminal shell is not adopted: Terminal is an app bundle, not an adopting rule.
            proc(505, "Terminal", "/Applications/Utilities/Terminal.app/Contents/MacOS/Terminal", 10),
            dev(506, 505, "htop", "/opt/homebrew/bin/htop", &[], None),
            // A recognised child keeps its own group.
            dev(507, 502, "cargo", "/Users/me/.cargo/bin/cargo", &[], None),
        ]);
        let groups = GroupingEngine::new().classify(&processes);
        assert_eq!(group_of(&groups, 501), "Vite · shop");
        assert_eq!(group_of(&groups, 503), "Claude Code · diskMon");
        assert_eq!(group_of(&groups, 504), "Claude Code · diskMon");
        assert_eq!(group_of(&groups, 506), "htop");
        assert_eq!(group_of(&groups, 507), "Rust Builds (cargo/rustc)");
    }

    #[test]
    fn diskmon_is_never_adopted() {
        // Started from a shell inside Claude Code, diskMon stays its own group, so ignoring
        // its own PID in alerts can't hide the whole Claude Code session.
        let processes = HashMap::from([
            dev(700, 1, "2.1.346", "/Users/me/.local/share/claude/versions/2.1.346", &[], Some("/Users/me/work/diskMon")),
            dev(701, 700, "zsh", "/bin/zsh", &[], None),
            dev(702, 701, "resource-ui", "/Users/me/work/diskMon/target/release/resource-ui", &[], None),
            proc(703, "diskMon", "/Applications/diskMon.app/Contents/MacOS/diskMon", 10),
        ]);
        let groups = GroupingEngine::new().classify(&processes);
        assert_eq!(group_of(&groups, 702), "diskMon");
        assert_eq!(group_of(&groups, 703), "diskMon");
        assert_eq!(group_of(&groups, 701), "Claude Code · diskMon");
    }

    #[test]
    fn runtimes_bundled_in_apps_stay_with_their_app() {
        let processes = HashMap::from([
            dev(800, 1, "java", "/Applications/Android Studio.app/Contents/jbr/Contents/Home/bin/java", &["java", "-jar", "studio-helper.jar"], None),
            dev(801, 1, "java", "/Applications/Android Studio.app/Contents/jbr/Contents/Home/bin/java", &["java", "org.gradle.launcher.daemon.bootstrap.GradleDaemon"], None),
            dev(802, 1, "node", "/Applications/Utilities/Adobe Creative Cloud Experience/CCXProcess/CCXProcess.app/Contents/MacOS/../libs/node", &["node", "main.js"], None),
            dev(803, 1, "Python", "/Library/Frameworks/Python.framework/Versions/3.12/Resources/Python.app/Contents/MacOS/Python", &["python3", "-m", "mcp_server_fetch"], None),
            // Next.js renames its process on Linux; its executable is still node.
            dev(804, 1, "next-server (v1", "/usr/bin/node", &["next-server (v15.1.0)"], Some("/home/me/shop")),
            // Named after a rule key, but not that tool.
            proc(805, "codex", "/opt/tools/codex", 10),
        ]);
        let groups = GroupingEngine::new().classify(&processes);
        assert_eq!(group_of(&groups, 800), "Android Studio");
        assert_eq!(group_of(&groups, 801), "Gradle", "a recognised command line still wins");
        assert_eq!(group_of(&groups, 802), "CCXProcess");
        assert_eq!(group_of(&groups, 803), "MCP Servers");
        assert_eq!(group_of(&groups, 804), "Next.js · shop");
        let fake = groups.iter().find(|g| g.member_pids.contains(&805)).unwrap();
        assert_eq!((fake.name.as_str(), fake.id.as_str()), ("codex", "proc:codex"));
    }

    #[test]
    fn user_rules_come_first_and_bad_files_are_explained() {
        let user = parse_rules(
            r#"
            [[group]]
            key = "billing_api"
            name = "Billing API"
            category = "DevServer"
            args = ["Billing-Server.js"]
            "#,
        )
        .unwrap();
        let processes = HashMap::from([dev(600, 1, "node", "/usr/local/bin/node", &["node", "billing-server.js"], Some("/srv/billing"))]);
        let groups = GroupingEngine::with_user_rules(user).classify(&processes);
        assert_eq!(group_of(&groups, 600), "Billing API", "user rules win over the built-in Node.js rule");

        let missing = parse_rules("[[group]]\nkey = \"x\"\nname = \"X\"\ncategory = \"Ide\"\n").unwrap_err();
        assert!(missing.contains("nothing to match"), "{missing}");
        let typo = parse_rules("[[group]]\nkey = \"x\"\nname = \"X\"\ncategory = \"Ide\"\nnmes = [\"x\"]\n").unwrap_err();
        assert!(typo.contains("nmes"), "{typo}");
        let category = parse_rules("[[group]]\nkey = \"x\"\nname = \"X\"\ncategory = \"Editor\"\nnames = [\"x\"]\n").unwrap_err();
        assert!(category.contains("Editor"), "{category}");
    }

    #[test]
    fn project_folders_from_node_modules_paths() {
        assert_eq!(project_from_node_modules("/Users/me/shop/node_modules/.bin/next").as_deref(), Some("shop"));
        assert_eq!(project_from_node_modules("C:\\code\\shop\\node_modules\\vite\\bin\\vite.js").as_deref(), Some("shop"));
        assert_eq!(project_from_node_modules("--require=/x/shop/node_modules/a").as_deref(), Some("shop"));
        assert_eq!(project_from_node_modules("/opt/homebrew/lib/node_modules/x/cli.js"), None);
        assert_eq!(project_from_node_modules("/Users/me/.npm/_npx/abc/node_modules/.bin/x"), None);
        assert_eq!(project_from_node_modules("C:\\Users\\me\\AppData\\Roaming\\npm\\node_modules\\x"), None);
    }

    #[test]
    fn runtimes() {
        for name in ["node", "Node.exe", "python3.12", "Python", "java", "bun"] {
            assert!(is_runtime(name), "{name}");
        }
        for name in ["claude", "nodemon-helper", "Code Helper", "javac"] {
            assert!(!is_runtime(name), "{name}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_kernel_threads_root_daemons_and_snaps() {
        let mut kworker = proc(300, "kworker/0:1", "/", 0);
        kworker.1.info.executable_path = None;
        kworker.1.info.ppid = 2;
        let mut daemon = proc(301, "systemd-journald", "/", 40);
        daemon.1.info.executable_path = None;
        daemon.1.info.user_id = 0;
        let mut resolver = proc(304, "systemd-resolve", "/", 12);
        resolver.1.info.executable_path = None;
        resolver.1.info.user_id = 101;
        let processes = HashMap::from([
            kworker,
            daemon,
            resolver,
            proc(302, "spotify", "/snap/spotify/80/usr/share/spotify/spotify", 300),
            proc(303, "htop", "/usr/bin/htop", 5),
        ]);
        let groups = GroupingEngine::new().classify(&processes);
        let find = |name: &str| groups.iter().find(|g| g.name == name);
        assert_eq!(find("Linux System Services").map(|g| g.member_pids.len()), Some(3));
        assert!(find("spotify").is_some());
        assert_eq!(find("htop").map(|g| g.category.clone()), Some(GroupCategory::UserApplication));
    }

    #[test]
    fn outermost_bundle_is_used() {
        let p = std::path::Path::new("/Applications/Foo.app/Contents/Frameworks/Bar.app/Contents/MacOS/Bar");
        assert_eq!(outermost_app_bundle(p).as_deref(), Some("Foo"));
        assert_eq!(outermost_app_bundle(std::path::Path::new("/usr/local/bin/node")), None);
    }
}
