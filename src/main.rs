mod logo;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use plist::Value as PlistValue;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

const FILE_PLACEHOLDER: &str = "__FILE__";
const LEGACY_YAML: &str = ".hazel_replacement/config.yaml";
const FIRST_LINE_MAX_BYTES: usize = 4096;
const POLL_INTERVAL_SECS: u64 = 2;
const SETTLE_MS: u64 = 250;
const PRODUCED_TTL: Duration = Duration::from_secs(10);

// ===========================================================================
// CLI
// ===========================================================================

#[derive(Parser, Debug)]
#[command(name = "sharktopus", about = "Automatic file organization service", before_help = logo::LOGO)]
struct Cli {
    /// Suppress all output (including logo)
    #[arg(long, short = 'S', global = true)]
    silent: bool,

    #[command(subcommand)]
    command: CommandKind,
}

#[derive(Subcommand, Debug)]
enum CommandKind {
    #[command(before_help = logo::LOGO)]
    AddRule(AddRuleArgs),
    #[command(before_help = logo::LOGO)]
    RemoveRule(RemoveRuleArgs),
    #[command(before_help = logo::LOGO)]
    ToggleRule(ToggleRuleArgs),
    #[command(before_help = logo::LOGO)]
    ListRules(ListRulesArgs),
    #[command(before_help = logo::LOGO)]
    Toggle(ToggleArgs),
    #[command(before_help = logo::LOGO)]
    Rules,
    #[command(before_help = logo::LOGO)]
    Status,
    #[command(before_help = logo::LOGO)]
    Run,
    #[command(before_help = logo::LOGO)]
    Migrate,
}

/// Author a simple rule. Complex multi-step pipelines are edited directly in
/// rules.json (use `sharktopus rules` to open it).
#[derive(Args, Debug)]
struct AddRuleArgs {
    #[arg(long)]
    name: String,
    #[arg(long, default_value_t = default_seniority())]
    seniority: i64,
    #[arg(long)]
    guard: bool,
    // --- match conditions (all provided must hold) ---
    #[arg(long = "in-dir")]
    in_dir: Vec<String>,
    #[arg(long = "source-domain")]
    source_domain: Vec<String>,
    #[arg(long)]
    glob: Vec<String>,
    #[arg(long)]
    ext: Vec<String>,
    #[arg(long = "first-line-equals")]
    first_line_equals: Option<String>,
    #[arg(long = "first-line-prefix")]
    first_line_prefix: Option<String>,
    #[arg(long = "first-line-regex")]
    first_line_regex: Option<String>,
    // --- steps (move runs before run) ---
    #[arg(long = "move-to")]
    move_to: Option<String>,
    #[arg(long)]
    run: Option<String>,
    #[arg(long = "on-failure", default_value = "stop")]
    on_failure: FailurePolicy,
}

#[derive(Args, Debug)]
struct RemoveRuleArgs {
    #[arg(long, conflicts_with = "id")]
    name: Option<String>,
    #[arg(long)]
    id: Option<String>,
}

#[derive(Args, Debug)]
struct ToggleRuleArgs {
    #[arg(long)]
    name: String,
    #[arg(long, conflicts_with = "disable")]
    enable: bool,
    #[arg(long)]
    disable: bool,
}

#[derive(Args, Debug)]
struct ListRulesArgs {
    #[arg(long)]
    enabled: bool,
}

#[derive(Args, Debug)]
struct ToggleArgs {
    #[arg(long, conflicts_with = "disable")]
    enable: bool,
    #[arg(long)]
    disable: bool,
}

// ===========================================================================
// Model (canonical, single rule shape)
// ===========================================================================

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Rule {
    id: String,
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_seniority")]
    seniority: i64,
    #[serde(default)]
    guard: bool,
    #[serde(rename = "match")]
    match_: Match,
    #[serde(default)]
    steps: Vec<Step>,
}

/// Conjunction of conditions. Every present condition must hold (AND); within
/// a single list condition, any element matching is enough (OR). An absent
/// condition imposes no constraint.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
struct Match {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    in_dir: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    source_domain: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    glob: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ext: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_line: Option<LineMatch>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum LineMatch {
    Equals(String),
    Prefix(String),
    Regex(String),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Step {
    Move(MoveStep),
    Run(RunStep),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct MoveStep {
    /// Target directory. The file keeps its name (collisions auto-suffix).
    to: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct RunStep {
    command: String,
    #[serde(default)]
    on_failure: FailurePolicy,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
enum FailurePolicy {
    #[default]
    Stop,
    Continue,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Settings {
    #[serde(default = "default_log_level")]
    log_level: String,
    #[serde(default = "default_log_file")]
    log_file: String,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            log_level: default_log_level(),
            log_file: default_log_file(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Config {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    settings: Settings,
    #[serde(default)]
    watch_directories: Vec<String>,
    #[serde(default)]
    rules: Vec<Rule>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            settings: Settings::default(),
            watch_directories: Vec::new(),
            rules: Vec::new(),
        }
    }
}

// ===========================================================================
// Entry / dispatch
// ===========================================================================

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let silent = args.iter().any(|a| a == "--silent" || a == "-S");

    // Handle -v / --version before clap: print logo + version (or bare version if silent)
    if args.len() == 2 && (args[1] == "-v" || args[1] == "--version") {
        if !silent {
            logo::print_logo_with_version();
        } else {
            println!("sharktopus {}", env!("CARGO_PKG_VERSION"));
        }
        std::process::exit(0);
    }

    let cli = Cli::parse();
    if !cli.silent {
        logo::print_logo();
    }
    run(cli)
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        CommandKind::AddRule(args) => add_rule(args),
        CommandKind::RemoveRule(args) => remove_rule(args),
        CommandKind::ToggleRule(args) => toggle_rule(args),
        CommandKind::ListRules(args) => list_rules(args),
        CommandKind::Toggle(args) => toggle(args),
        CommandKind::Rules => open_rules(),
        CommandKind::Status => status(),
        CommandKind::Run => run_service(),
        CommandKind::Migrate => migrate().map(|_| ()),
    }
}

// ===========================================================================
// Commands
// ===========================================================================

fn add_rule(args: AddRuleArgs) -> Result<()> {
    let mut config = load_or_migrate_config()?;

    if config.rules.iter().any(|rule| rule.name == args.name) {
        return Err(anyhow!("rule named '{}' already exists", args.name));
    }

    let first_line = build_line_match(
        args.first_line_equals.as_deref(),
        args.first_line_prefix.as_deref(),
        args.first_line_regex.as_deref(),
    )?;

    let match_ = Match {
        in_dir: args.in_dir,
        source_domain: args.source_domain,
        glob: args.glob,
        ext: args.ext.iter().map(|e| normalize_ext(e)).collect(),
        first_line,
    };

    let mut steps = Vec::new();
    if let Some(to) = args.move_to {
        steps.push(Step::Move(MoveStep { to }));
    }
    if let Some(command) = args.run {
        steps.push(Step::Run(RunStep {
            command,
            on_failure: args.on_failure,
        }));
    }

    let rule = Rule {
        id: new_rule_id(),
        name: args.name,
        enabled: true,
        seniority: args.seniority,
        guard: args.guard,
        match_,
        steps,
    };

    validate_rule(&rule).with_context(|| format!("invalid rule '{}'", rule.name))?;

    println!("Added rule '{}' ({})", rule.name, rule.id);
    config.rules.push(rule);
    save_config(&config)
}

fn build_line_match(
    equals: Option<&str>,
    prefix: Option<&str>,
    regex: Option<&str>,
) -> Result<Option<LineMatch>> {
    match (equals, prefix, regex) {
        (None, None, None) => Ok(None),
        (Some(s), None, None) => Ok(Some(LineMatch::Equals(s.to_string()))),
        (None, Some(s), None) => Ok(Some(LineMatch::Prefix(s.to_string()))),
        (None, None, Some(s)) => {
            regex::Regex::new(s).context("invalid --first-line-regex")?;
            Ok(Some(LineMatch::Regex(s.to_string())))
        }
        _ => bail!("provide at most one of --first-line-equals/-prefix/-regex"),
    }
}

fn remove_rule(args: RemoveRuleArgs) -> Result<()> {
    let mut config = load_config()?;
    let before = config.rules.len();

    match (args.name, args.id) {
        (Some(name), None) => config.rules.retain(|rule| rule.name != name),
        (None, Some(id)) => config.rules.retain(|rule| rule.id != id),
        _ => return Err(anyhow!("provide --name or --id")),
    }

    if config.rules.len() == before {
        return Err(anyhow!("no matching rule found"));
    }

    save_config(&config)?;
    println!("Rule removed");
    Ok(())
}

fn toggle_rule(args: ToggleRuleArgs) -> Result<()> {
    let mut config = load_config()?;
    let rule = config
        .rules
        .iter_mut()
        .find(|rule| rule.name == args.name)
        .ok_or_else(|| anyhow!("rule '{}' not found", args.name))?;

    rule.enabled = if args.enable {
        true
    } else if args.disable {
        false
    } else {
        !rule.enabled
    };

    let state = if rule.enabled { "enabled" } else { "disabled" };
    println!("Rule '{}' is now {}", rule.name, state);
    save_config(&config)
}

fn list_rules(args: ListRulesArgs) -> Result<()> {
    let config = load_or_migrate_config()?;
    let mut rules: Vec<&Rule> = config.rules.iter().collect();

    if args.enabled {
        rules.retain(|rule| rule.enabled);
    }

    if rules.is_empty() {
        println!("No rules found");
        return Ok(());
    }

    println!(
        "Sharktopus: {}",
        if config.enabled { "ENABLED" } else { "DISABLED" }
    );
    println!(
        "{:<10} {:<26} {:<5} {:<4} {:<24} {}",
        "ID", "Name", "Sen", "Grd", "Match", "Steps"
    );
    println!("{}", "-".repeat(100));

    for rule in rules {
        println!(
            "{:<10} {:<26} {:<5} {:<4} {:<24} {}",
            rule.id,
            truncate(&rule.name, 26),
            rule.seniority,
            if rule.guard { "yes" } else { "" },
            truncate(&describe_match(&rule.match_), 24),
            describe_steps(&rule.steps),
        );
    }

    Ok(())
}

fn describe_match(m: &Match) -> String {
    let mut parts = Vec::new();
    if !m.in_dir.is_empty() {
        parts.push(format!("dir={}", m.in_dir.join("|")));
    }
    if !m.source_domain.is_empty() {
        parts.push(format!("src={}", m.source_domain.join("|")));
    }
    if !m.glob.is_empty() {
        parts.push(format!("glob={}", m.glob.join("|")));
    }
    if !m.ext.is_empty() {
        parts.push(format!("ext={}", m.ext.join("|")));
    }
    if m.first_line.is_some() {
        parts.push("first_line".to_string());
    }
    if parts.is_empty() {
        "<any>".to_string()
    } else {
        parts.join(" & ")
    }
}

fn describe_steps(steps: &[Step]) -> String {
    steps
        .iter()
        .map(|step| match step {
            Step::Move(m) => format!("move->{}", m.to),
            Step::Run(r) => format!("run:{}", r.command),
        })
        .collect::<Vec<_>>()
        .join(" ; ")
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let head: String = text.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

fn toggle(args: ToggleArgs) -> Result<()> {
    let mut config = load_or_migrate_config()?;
    config.enabled = if args.enable {
        true
    } else if args.disable {
        false
    } else {
        !config.enabled
    };
    save_config(&config)?;
    println!(
        "Sharktopus is now {}",
        if config.enabled { "enabled" } else { "disabled" }
    );
    Ok(())
}

fn open_rules() -> Result<()> {
    ensure_config_exists()?;
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| "code".to_string());
    let status = Command::new(editor).arg(config_path()).status();

    if status.is_err() {
        Command::new("open")
            .arg(config_path())
            .status()
            .context("failed to open rules file")?;
    }

    Ok(())
}

fn status() -> Result<()> {
    let config = load_or_migrate_config()?;
    println!(
        "Sharktopus [{}]",
        if config.enabled { "ENABLED" } else { "DISABLED" }
    );
    let guards = config.rules.iter().filter(|r| r.guard).count();
    println!("  Rules: {} ({} guard)", config.rules.len(), guards);
    println!("  Watch dirs: {}", effective_watch_dirs(&config).len());
    println!("  Config: {}", config_path().display());
    Ok(())
}

// ===========================================================================
// Service
// ===========================================================================

struct RuntimeState {
    enabled: bool,
    config: Config,
    config_mtime: Option<SystemTime>,
}

/// Short-lived record of paths Sharktopus itself produced (e.g. a move into a
/// watched directory), so the resulting filesystem event does not re-enter the
/// pipeline and loop.
#[derive(Clone, Default)]
struct ProducedGuard {
    inner: Arc<Mutex<HashMap<PathBuf, Instant>>>,
}

impl ProducedGuard {
    fn mark(&self, path: &Path) {
        let mut guard = self.inner.lock().unwrap();
        guard.insert(path.to_path_buf(), Instant::now());
        guard.retain(|_, t| t.elapsed() < PRODUCED_TTL);
    }

    fn recently_produced(&self, path: &Path) -> bool {
        let mut guard = self.inner.lock().unwrap();
        guard.retain(|_, t| t.elapsed() < PRODUCED_TTL);
        guard.contains_key(path)
    }
}

fn run_service() -> Result<()> {
    let config = load_or_migrate_config()?;
    validate_config(&config)?;

    let state = Arc::new(Mutex::new(RuntimeState {
        enabled: config.enabled,
        config: config.clone(),
        config_mtime: rules_mtime(),
    }));

    if !config.enabled {
        println!("Sharktopus is globally disabled; no rules will be applied.");
    }

    create_rule_directories(&config)?;

    let watch_dirs = effective_watch_dirs(&config);
    if watch_dirs.is_empty() {
        return Err(anyhow!("no watch directories configured"));
    }

    let produced = ProducedGuard::default();

    // Worker: settle + select + run pipelines OFF the watcher thread so a slow
    // external command never stalls event delivery.
    let (work_tx, work_rx) = mpsc::channel::<PathBuf>();
    let worker_state = Arc::clone(&state);
    let worker_produced = produced.clone();
    let _worker = thread::spawn(move || {
        while let Ok(path) = work_rx.recv() {
            let snapshot = {
                let s = worker_state.lock().unwrap();
                (s.enabled, s.config.clone())
            };
            if !snapshot.0 {
                continue;
            }
            if let Err(error) = process_path(&snapshot.1, &path, &worker_produced) {
                eprintln!("error processing {}: {error}", path.display());
            }
        }
    });

    // Poller: live-reload rules.json on mtime change.
    let poller_state = Arc::clone(&state);
    let _poller = thread::spawn(move || config_poller(poller_state));

    // Sweep files already present at startup.
    if config.enabled {
        for path in existing_candidate_files(&config) {
            let _ = work_tx.send(path);
        }
    }

    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let mut watcher = notify::recommended_watcher(tx).context("failed to create watcher")?;
    for dir in &watch_dirs {
        fs::create_dir_all(dir)
            .with_context(|| format!("failed to create watch dir {}", dir.display()))?;
        watcher
            .watch(dir, RecursiveMode::Recursive)
            .with_context(|| format!("failed to watch {}", dir.display()))?;
        println!("Watching {}", dir.display());
    }

    loop {
        match rx.recv() {
            Ok(Ok(event)) => {
                if should_handle_event(&event) {
                    for path in event.paths {
                        let _ = work_tx.send(path);
                    }
                }
            }
            Ok(Err(error)) => eprintln!("watch error: {error}"),
            Err(error) => return Err(anyhow!("watch channel closed: {error}")),
        }
    }
}

fn config_poller(state: Arc<Mutex<RuntimeState>>) {
    loop {
        thread::sleep(Duration::from_secs(POLL_INTERVAL_SECS));

        let mtime = rules_mtime();
        let needs_reload = {
            let s = state.lock().unwrap();
            mtime != s.config_mtime
        };
        if !needs_reload {
            continue;
        }

        let new_config = match load_config() {
            Ok(c) => c,
            Err(error) => {
                eprintln!("Config reload failed (keeping old state): {error}");
                continue;
            }
        };
        if let Err(error) = validate_config(&new_config) {
            eprintln!("Config reload rejected (keeping old state): {error}");
            continue;
        }

        let was_enabled;
        {
            let mut s = state.lock().unwrap();
            was_enabled = s.enabled;
            s.enabled = new_config.enabled;
            s.config = new_config.clone();
            s.config_mtime = mtime;
        }

        if was_enabled && !new_config.enabled {
            println!("Service entering sleep mode (enabled=false)");
        } else if !was_enabled && new_config.enabled {
            println!("Service waking up (enabled=true)");
        }
        println!(
            "Config reloaded: enabled={}, {} rules",
            new_config.enabled,
            new_config.rules.len()
        );
    }
}

fn effective_watch_dirs(config: &Config) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let push = |p: PathBuf, dirs: &mut Vec<PathBuf>| {
        let resolved = fs::canonicalize(&p).unwrap_or(p);
        if !dirs.iter().any(|d| is_same_or_child_dir(d, &resolved) && is_same_or_child_dir(&resolved, d)) {
            dirs.push(resolved);
        }
    };

    for d in &config.watch_directories {
        push(expand_path(d), &mut dirs);
    }
    // A rule scoped to a directory implies that directory should be watched.
    for rule in config.rules.iter().filter(|r| r.enabled) {
        for d in &rule.match_.in_dir {
            push(expand_path(d), &mut dirs);
        }
    }
    if dirs.is_empty() && config.rules.iter().any(|r| r.enabled) {
        if let Some(home) = dirs::home_dir() {
            push(home.join("Downloads"), &mut dirs);
        }
    }
    dirs
}

fn existing_candidate_files(config: &Config) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in effective_watch_dirs(config) {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                files.push(path);
            }
        }
    }
    files
}

fn process_path(config: &Config, path: &Path, produced: &ProducedGuard) -> Result<()> {
    if !is_candidate_file(path) {
        return Ok(());
    }
    thread::sleep(Duration::from_millis(SETTLE_MS));
    if !is_candidate_file(path) {
        return Ok(());
    }
    if produced.recently_produced(path) {
        return Ok(());
    }

    // Guard pre-pass: a matching deny-list rule stops everything.
    for rule in config.rules.iter().filter(|r| r.enabled && r.guard) {
        if rule_matches(rule, path) {
            eprintln!("Guard '{}' protects {}", rule.name, path.display());
            return Ok(());
        }
    }

    // Single-winner selection among ordinary rules.
    let mut winners: Vec<(usize, &Rule)> = config
        .rules
        .iter()
        .enumerate()
        .filter(|(_, r)| r.enabled && !r.guard && rule_matches(r, path))
        .collect();
    if winners.is_empty() {
        return Ok(());
    }
    winners.sort_by(|a, b| b.1.seniority.cmp(&a.1.seniority).then(a.0.cmp(&b.0)));
    let (_, winner) = winners[0];

    if winners.len() > 1 {
        let losing: Vec<String> = winners[1..]
            .iter()
            .map(|(_, r)| format!("{} (s={})", r.name, r.seniority))
            .collect();
        eprintln!(
            "Winner {} (s={}) overrode: {}",
            winner.name,
            winner.seniority,
            losing.join(", ")
        );
    } else {
        eprintln!("Rule match ({}): {}", winner.name, path.display());
    }

    execute_pipeline(&winner.steps, path, produced)
}

/// Thread the path through the pipeline. `move` returns its destination, which
/// becomes the input to the next step; `run` is path-preserving.
fn execute_pipeline(steps: &[Step], start: &Path, produced: &ProducedGuard) -> Result<()> {
    let mut current = start.to_path_buf();
    for step in steps {
        match step {
            Step::Move(m) => {
                let dest_dir = expand_path(&m.to);
                match move_file(&current, &dest_dir) {
                    Ok(new_path) => {
                        produced.mark(&new_path);
                        current = new_path;
                    }
                    Err(error) => {
                        eprintln!("move step failed (stopping pipeline): {error}");
                        return Ok(());
                    }
                }
            }
            Step::Run(r) => {
                if let Err(error) = run_command(&r.command, &current) {
                    match r.on_failure {
                        FailurePolicy::Stop => {
                            eprintln!("run step failed (stopping pipeline): {error}");
                            return Ok(());
                        }
                        FailurePolicy::Continue => {
                            eprintln!("run step failed (continuing): {error}");
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

// ===========================================================================
// Matching
// ===========================================================================

fn rule_matches(rule: &Rule, path: &Path) -> bool {
    let m = &rule.match_;
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };

    if !m.in_dir.is_empty() {
        let Some(parent) = path.parent() else {
            return false;
        };
        let ok = m.in_dir.iter().any(|d| {
            let base = expand_path(d);
            is_same_or_child_dir(parent, &base)
        });
        if !ok {
            return false;
        }
    }

    if !m.ext.is_empty() {
        let lower = name.to_lowercase();
        if !m.ext.iter().any(|e| lower.ends_with(&normalize_ext(e))) {
            return false;
        }
    }

    if !m.glob.is_empty() && !m.glob.iter().any(|g| glob_matches(g, name)) {
        return false;
    }

    if !m.source_domain.is_empty() {
        let where_from = download_source(path);
        if !source_domain_matches(&m.source_domain, where_from.as_deref()) {
            return false;
        }
    }

    if let Some(line_match) = &m.first_line {
        match read_first_line(path) {
            Some(line) => {
                if !line_matches(line_match, &line) {
                    return false;
                }
            }
            None => return false,
        }
    }

    true
}

fn source_domain_matches(domains: &[String], where_from: Option<&str>) -> bool {
    let Some(where_from) = where_from else {
        return false;
    };
    let haystack = where_from.to_lowercase();
    domains
        .iter()
        .any(|d| haystack.contains(&d.to_lowercase()))
}

fn line_matches(line_match: &LineMatch, line: &str) -> bool {
    match line_match {
        LineMatch::Equals(s) => line == s,
        LineMatch::Prefix(s) => line.starts_with(s),
        LineMatch::Regex(p) => regex::Regex::new(p).map(|r| r.is_match(line)).unwrap_or(false),
    }
}

/// Read up to the first newline or FIRST_LINE_MAX_BYTES, whichever comes first.
/// A NUL byte or invalid UTF-8 in that window means "binary" -> no match.
fn read_first_line(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut handle = file.take(FIRST_LINE_MAX_BYTES as u64);
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        match handle.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if byte[0] == 0 {
                    return None;
                }
                buf.push(byte[0]);
            }
            Err(_) => return None,
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf).ok()
}

fn glob_matches(pattern: &str, value: &str) -> bool {
    fnmatch_regex::glob_to_regex(pattern)
        .map(|regex| regex.is_match(value))
        .unwrap_or(false)
}

fn normalize_ext(ext: &str) -> String {
    let trimmed = ext.trim();
    let bare = trimmed.strip_prefix('.').unwrap_or(trimmed);
    format!(".{}", bare.to_lowercase())
}

// ===========================================================================
// Actions
// ===========================================================================

fn run_command(command: &str, path: &Path) -> Result<()> {
    let quoted = shell_quote(&path.to_string_lossy());
    let command = if command.contains(FILE_PLACEHOLDER) {
        command.replace(FILE_PLACEHOLDER, &quoted)
    } else {
        format!("{command} {quoted}")
    };

    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(&command);
    if let Some(parent) = path.parent() {
        if parent.is_dir() {
            cmd.current_dir(parent);
        }
    }
    let status = cmd
        .status()
        .with_context(|| format!("failed to run command: {command}"))?;
    if !status.success() {
        return Err(anyhow!("command failed with status {status}: {command}"));
    }
    Ok(())
}

/// Single-quote for /bin/sh: wrap in '…' and replace embedded ' with '\''.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn move_file(path: &Path, destination_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(destination_dir)
        .with_context(|| format!("failed to create {}", destination_dir.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("invalid source path"))?;
    let destination = unique_destination(destination_dir, file_name);
    if destination == path {
        return Ok(destination);
    }
    fs::rename(path, &destination)
        .or_else(|_| {
            fs::copy(path, &destination)?;
            fs::remove_file(path)
        })
        .with_context(|| {
            format!(
                "failed to move {} to {}",
                path.display(),
                destination.display()
            )
        })?;
    println!("Moved {} -> {}", path.display(), destination.display());
    Ok(destination)
}

fn unique_destination(destination_dir: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
    let first = destination_dir.join(file_name);
    if !first.exists() {
        return first;
    }
    let original = Path::new(file_name);
    let stem = original
        .file_stem()
        .and_then(|item| item.to_str())
        .unwrap_or("file");
    let extension = original.extension().and_then(|item| item.to_str());
    for index in 1.. {
        let candidate_name = match extension {
            Some(extension) => format!("{stem}_{index}.{extension}"),
            None => format!("{stem}_{index}"),
        };
        let candidate = destination_dir.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!()
}

fn create_rule_directories(config: &Config) -> Result<()> {
    for rule in config.rules.iter().filter(|r| r.enabled) {
        for step in &rule.steps {
            if let Step::Move(m) = step {
                fs::create_dir_all(expand_path(&m.to))?;
            }
        }
    }
    for dir in effective_watch_dirs(config) {
        fs::create_dir_all(&dir)?;
    }
    Ok(())
}

// ===========================================================================
// Validation
// ===========================================================================

fn validate_config(config: &Config) -> Result<()> {
    let mut seen_names = std::collections::HashSet::new();
    let mut seen_ids = std::collections::HashSet::new();
    for rule in &config.rules {
        if !seen_names.insert(&rule.name) {
            bail!("duplicate rule name '{}'", rule.name);
        }
        if !seen_ids.insert(&rule.id) {
            bail!("duplicate rule id '{}'", rule.id);
        }
        validate_rule(rule)?;
    }
    warn_overlaps(config);
    Ok(())
}

fn validate_rule(rule: &Rule) -> Result<()> {
    if rule.guard {
        if !rule.steps.is_empty() {
            bail!("guard rule '{}' must have no steps", rule.name);
        }
        if match_is_empty(&rule.match_) {
            bail!("guard rule '{}' needs at least one match condition", rule.name);
        }
    } else if rule.steps.is_empty() {
        bail!(
            "rule '{}' has no steps (add move/run, or mark it guard)",
            rule.name
        );
    }

    for step in &rule.steps {
        match step {
            Step::Move(m) => {
                if m.to.trim().is_empty() {
                    bail!("move step in rule '{}' has empty destination", rule.name);
                }
            }
            Step::Run(r) => {
                if r.command.trim().is_empty() {
                    bail!("run step in rule '{}' has empty command", rule.name);
                }
                if !r.command.contains(FILE_PLACEHOLDER) {
                    eprintln!(
                        "warning: run step in rule '{}' has no {FILE_PLACEHOLDER}; path will be appended",
                        rule.name
                    );
                }
            }
        }
    }

    if let Some(LineMatch::Regex(p)) = &rule.match_.first_line {
        regex::Regex::new(p)
            .with_context(|| format!("rule '{}' has an invalid first_line regex", rule.name))?;
    }

    if !rule.guard && match_is_empty(&rule.match_) {
        eprintln!(
            "warning: rule '{}' has an empty match and will fire on every file",
            rule.name
        );
    }

    Ok(())
}

fn match_is_empty(m: &Match) -> bool {
    m.in_dir.is_empty()
        && m.source_domain.is_empty()
        && m.glob.is_empty()
        && m.ext.is_empty()
        && m.first_line.is_none()
}

/// Best-effort lint: two enabled, non-guard rules at the same seniority whose
/// match conditions plainly intersect. Not exhaustive; surfaces the common
/// "two rules both claim this file" case (e.g. somesite vs media on a .mp4).
fn warn_overlaps(config: &Config) {
    let rules: Vec<&Rule> = config
        .rules
        .iter()
        .filter(|r| r.enabled && !r.guard)
        .collect();
    for i in 0..rules.len() {
        for j in (i + 1)..rules.len() {
            let (a, b) = (rules[i], rules[j]);
            if a.seniority == b.seniority && matches_may_overlap(&a.match_, &b.match_) {
                eprintln!(
                    "warning: rules '{}' and '{}' share seniority {} and may both match the same file; order decides the winner",
                    a.name, b.name, a.seniority
                );
            }
        }
    }
}

fn matches_may_overlap(a: &Match, b: &Match) -> bool {
    let ext_overlap = a.ext.is_empty()
        || b.ext.is_empty()
        || a.ext.iter().any(|e| b.ext.contains(e));
    let glob_overlap = a.glob.is_empty()
        || b.glob.is_empty()
        || a.glob.iter().any(|g| b.glob.contains(g));
    ext_overlap && glob_overlap
}

// ===========================================================================
// Config IO / migration
// ===========================================================================

fn load_or_migrate_config() -> Result<Config> {
    if !config_path().exists() {
        migrate()?;
    }
    load_config()
}

fn ensure_config_exists() -> Result<()> {
    if !config_path().exists() {
        save_config(&Config::default())?;
    }
    Ok(())
}

fn load_config() -> Result<Config> {
    ensure_config_exists()?;
    let content = fs::read_to_string(config_path()).context("failed to read config")?;
    serde_json::from_str(&content).context("failed to parse config")
}

fn save_config(config: &Config) -> Result<()> {
    let path = config_path();
    let parent = path.parent().ok_or_else(|| anyhow!("invalid config path"))?;
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    let content = serde_json::to_string_pretty(config).context("failed to serialize config")?;
    fs::write(&path, format!("{content}\n"))
        .with_context(|| format!("failed to write {}", path.display()))
}

fn config_path() -> PathBuf {
    dirs::home_dir()
        .expect("home directory is required")
        .join(".config")
        .join("sharktopus")
        .join("rules.json")
}

fn legacy_yaml_path() -> PathBuf {
    dirs::home_dir()
        .expect("home directory is required")
        .join(LEGACY_YAML)
}

fn rules_mtime() -> Option<SystemTime> {
    fs::metadata(config_path()).ok()?.modified().ok()
}

/// Build a fresh canonical config. If a legacy config (current JSON shape with
/// `watch_rules`, or the older `.hazel_replacement` YAML) is found, translate
/// it into the canonical single-rule-shape model and write that.
fn migrate() -> Result<Config> {
    let config_path = config_path();
    if config_path.exists() {
        println!("Config already exists at {}", config_path.display());
        return load_config();
    }

    let legacy_value = read_legacy_value()?;
    let config = match legacy_value {
        Some(value) => {
            let migrated = migrate_legacy(&value)?;
            println!("Migrated legacy config to {}", config_path.display());
            println!("  Rules: {}", migrated.rules.len());
            migrated
        }
        None => {
            println!("Created fresh config at {}", config_path.display());
            Config::default()
        }
    };

    save_config(&config)?;
    Ok(config)
}

/// Look for a legacy config to migrate. The currently-running JSON config lives
/// at rules.json (already handled above); the pre-rewrite YAML lives under
/// `.hazel_replacement`. We also accept a JSON file at the rules.json path that
/// still carries the old `watch_rules`/`pattern`/`action` shape.
fn read_legacy_value() -> Result<Option<serde_json::Value>> {
    let yaml_path = legacy_yaml_path();
    if yaml_path.exists() {
        let text = fs::read_to_string(&yaml_path)
            .with_context(|| format!("failed to read {}", yaml_path.display()))?;
        let yaml: serde_yaml::Value =
            serde_yaml::from_str(&text).context("failed to parse legacy YAML")?;
        let json = serde_json::to_value(yaml).context("failed to convert legacy YAML")?;
        return Ok(Some(json));
    }
    Ok(None)
}

/// Translate a legacy config value (JSON-shaped) into the canonical model.
fn migrate_legacy(value: &serde_json::Value) -> Result<Config> {
    let mut config = Config::default();

    if let Some(enabled) = value.get("enabled").and_then(|v| v.as_bool()) {
        config.enabled = enabled;
    }
    if let Some(settings) = value.get("settings") {
        config.settings =
            serde_json::from_value(settings.clone()).context("invalid legacy settings")?;
    }

    // Legacy top-level CLI rules: {name, pattern, action, destination, command, seniority, enabled}
    if let Some(rules) = value.get("rules").and_then(|v| v.as_array()) {
        for legacy in rules {
            if let Some(rule) = migrate_legacy_cli_rule(legacy) {
                config.rules.push(rule);
            }
        }
    }

    // Legacy watch_rules: a watch_directory plus domain/type routing within it.
    if let Some(watch_rules) = value.get("watch_rules").and_then(|v| v.as_array()) {
        for wr in watch_rules {
            migrate_legacy_watch_rule(wr, &mut config);
        }
    }

    Ok(config)
}

fn migrate_legacy_cli_rule(value: &serde_json::Value) -> Option<Rule> {
    let name = value.get("name")?.as_str()?.to_string();
    let pattern = value.get("pattern").and_then(|v| v.as_str()).unwrap_or("*");
    let action = value.get("action").and_then(|v| v.as_str()).unwrap_or("move");
    let enabled = value.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
    let seniority = value
        .get("seniority")
        .and_then(|v| v.as_i64())
        .unwrap_or_else(default_seniority);

    let step = match action {
        "move" => Step::Move(MoveStep {
            to: value.get("destination").and_then(|v| v.as_str())?.to_string(),
        }),
        "run" => Step::Run(RunStep {
            command: value.get("command").and_then(|v| v.as_str())?.to_string(),
            on_failure: FailurePolicy::Stop,
        }),
        _ => return None,
    };

    Some(Rule {
        id: new_rule_id(),
        name,
        enabled,
        seniority,
        guard: false,
        match_: Match {
            glob: vec![pattern.to_string()],
            ..Match::default()
        },
        steps: vec![step],
    })
}

fn migrate_legacy_watch_rule(value: &serde_json::Value, config: &mut Config) {
    let wr_name = value
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("watch")
        .to_string();
    let Some(watch_dir) = value.get("watch_directory").and_then(|v| v.as_str()) else {
        return;
    };
    let watch_dir = watch_dir.to_string();
    let enabled = value.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);

    if !config.watch_directories.contains(&watch_dir) {
        config.watch_directories.push(watch_dir.clone());
    }

    let resolve = |dest: &str| -> String {
        let expanded = expand_path(dest);
        if expanded.is_absolute() {
            dest.to_string()
        } else {
            expand_path(&watch_dir).join(dest).to_string_lossy().to_string()
        }
    };

    // domain_rules: {key: {domain, extensions, destination, seniority}}
    if let Some(domain_rules) = value.get("domain_rules").and_then(|v| v.as_object()) {
        for (key, dr) in domain_rules {
            let Some(domain) = dr.get("domain").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(dest) = dr.get("destination").and_then(|v| v.as_str()) else {
                continue;
            };
            let exts = extract_extensions(dr);
            let seniority = dr
                .get("seniority")
                .and_then(|v| v.as_i64())
                .unwrap_or_else(default_seniority);
            config.rules.push(Rule {
                id: new_rule_id(),
                name: format!("{wr_name} / domain {key}"),
                enabled,
                seniority,
                guard: false,
                match_: Match {
                    in_dir: vec![watch_dir.clone()],
                    source_domain: vec![domain.to_string()],
                    ext: exts,
                    ..Match::default()
                },
                steps: vec![Step::Move(MoveStep { to: resolve(dest) })],
            });
        }
    }

    // redirect_domains + redirect_destination
    let redirect_domains: Vec<String> = value
        .get("redirect_domains")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if !redirect_domains.is_empty() {
        let redirect_dest = value
            .get("redirect_destination")
            .and_then(|v| v.as_str())
            .unwrap_or("tmp");
        config.rules.push(Rule {
            id: new_rule_id(),
            name: format!("{wr_name} / redirect"),
            enabled,
            seniority: default_seniority(),
            guard: false,
            match_: Match {
                in_dir: vec![watch_dir.clone()],
                source_domain: redirect_domains,
                ..Match::default()
            },
            steps: vec![Step::Move(MoveStep {
                to: resolve(redirect_dest),
            })],
        });
    }

    // type_rules: {key: {extensions, destination, seniority}}
    if let Some(type_rules) = value.get("type_rules").and_then(|v| v.as_object()) {
        for (key, tr) in type_rules {
            let Some(dest) = tr.get("destination").and_then(|v| v.as_str()) else {
                continue;
            };
            let exts = extract_extensions(tr);
            if exts.is_empty() {
                continue;
            }
            let seniority = tr
                .get("seniority")
                .and_then(|v| v.as_i64())
                .unwrap_or_else(default_seniority);
            config.rules.push(Rule {
                id: new_rule_id(),
                name: format!("{wr_name} / type {key}"),
                enabled,
                seniority,
                guard: false,
                match_: Match {
                    in_dir: vec![watch_dir.clone()],
                    ext: exts,
                    ..Match::default()
                },
                steps: vec![Step::Move(MoveStep { to: resolve(dest) })],
            });
        }
    }
}

fn extract_extensions(value: &serde_json::Value) -> Vec<String> {
    value
        .get("extensions")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(normalize_ext)
                .collect()
        })
        .unwrap_or_default()
}

// ===========================================================================
// Filesystem helpers
// ===========================================================================

fn should_handle_event(event: &Event) -> bool {
    matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Any
    )
}

fn is_candidate_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    path.is_file()
        && !name.starts_with('.')
        && !name.ends_with(".tmp")
        && !matches!(name, ".DS_Store" | "Thumbs.db" | ".localized")
}

fn expand_path(path: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(path).to_string())
}

fn is_same_or_child_dir(path: &Path, base: &Path) -> bool {
    if path == base || path.starts_with(base) {
        return true;
    }
    let path_canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let base_canon = fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
    if path_canon == base_canon || path_canon.starts_with(&base_canon) {
        return true;
    }
    let p_str = path_canon.to_string_lossy().to_lowercase();
    let b_str = base_canon.to_string_lossy().to_lowercase();
    p_str == b_str || p_str.starts_with(&format!("{b_str}/")) || p_str.starts_with(&format!("{b_str}\\"))
}

fn download_source(path: &Path) -> Option<String> {
    let data = xattr::get(path, "com.apple.metadata:kMDItemWhereFroms")
        .ok()
        .flatten()?;
    let value = PlistValue::from_reader(Cursor::new(data)).ok()?;
    match value {
        PlistValue::Array(values) => values.into_iter().find_map(|value| match value {
            PlistValue::String(text) => Some(text),
            _ => None,
        }),
        PlistValue::String(text) => Some(text),
        _ => None,
    }
}

fn new_rule_id() -> String {
    Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect::<String>()
        .to_uppercase()
}

fn default_true() -> bool {
    true
}

fn default_seniority() -> i64 {
    1
}

fn default_log_level() -> String {
    "INFO".to_string()
}

fn default_log_file() -> String {
    dirs::home_dir()
        .expect("home directory is required")
        .join(".config")
        .join("sharktopus")
        .join("sharktopus.log")
        .to_string_lossy()
        .to_string()
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn rule(name: &str, seniority: i64, match_: Match, steps: Vec<Step>) -> Rule {
        Rule {
            id: new_rule_id(),
            name: name.to_string(),
            enabled: true,
            seniority,
            guard: false,
            match_,
            steps,
        }
    }

    #[test]
    fn step_serializes_externally_tagged() {
        let mv = Step::Move(MoveStep { to: "/tmp/x".into() });
        assert_eq!(serde_json::to_string(&mv).unwrap(), r#"{"move":{"to":"/tmp/x"}}"#);
        let run = Step::Run(RunStep {
            command: "soupify -d __FILE__".into(),
            on_failure: FailurePolicy::Continue,
        });
        assert_eq!(
            serde_json::to_string(&run).unwrap(),
            r#"{"run":{"command":"soupify -d __FILE__","on_failure":"continue"}}"#
        );
    }

    #[test]
    fn line_match_serializes_externally_tagged() {
        let lm = LineMatch::Equals("#SOUP_AUTO_DESOUPIFY".into());
        assert_eq!(
            serde_json::to_string(&lm).unwrap(),
            r##"{"equals":"#SOUP_AUTO_DESOUPIFY"}"##
        );
    }

    #[test]
    fn run_step_defaults_on_failure_to_stop() {
        let parsed: Step = serde_json::from_str(r#"{"run":{"command":"x __FILE__"}}"#).unwrap();
        match parsed {
            Step::Run(r) => assert_eq!(r.on_failure, FailurePolicy::Stop),
            _ => panic!("expected run"),
        }
    }

    #[test]
    fn rule_round_trips_through_json() {
        let r = rule(
            "soup-from-somesite",
            20,
            Match {
                source_domain: vec!["somesite.com".into()],
                glob: vec!["*.soup.md".into()],
                ..Match::default()
            },
            vec![
                Step::Move(MoveStep {
                    to: "$HOME/soup/to_desoup".into(),
                }),
                Step::Run(RunStep {
                    command: "soupify -d __FILE__".into(),
                    on_failure: FailurePolicy::Continue,
                }),
            ],
        );
        let json = serde_json::to_string(&r).unwrap();
        let back: Rule = serde_json::from_str(&json).unwrap();
        assert_eq!(back, r);
        // The serialized field is "match", not "match_".
        assert!(json.contains("\"match\""));
    }

    #[test]
    fn normalize_ext_adds_dot_and_lowercases() {
        assert_eq!(normalize_ext("MP4"), ".mp4");
        assert_eq!(normalize_ext(".Soup.MD"), ".soup.md");
    }

    #[test]
    fn ext_matches_compound_suffix() {
        let r = rule(
            "soup",
            1,
            Match {
                ext: vec![normalize_ext(".soup.md")],
                ..Match::default()
            },
            vec![Step::Move(MoveStep { to: "/tmp".into() })],
        );
        assert!(rule_matches(&r, Path::new("/x/report.soup.md")));
        assert!(!rule_matches(&r, Path::new("/x/report.md")));
    }

    #[test]
    fn glob_matches_filename() {
        assert!(glob_matches("*.soup.md", "a.soup.md"));
        assert!(!glob_matches("*.soup.md", "a.md"));
    }

    #[test]
    fn in_dir_matches_subtree() {
        let dir = tempdir().unwrap();
        let base = dir.path();
        let sub = base.join("nested");
        fs::create_dir_all(&sub).unwrap();
        let file = sub.join("a.txt");
        fs::write(&file, "hi").unwrap();
        let r = rule(
            "txt",
            1,
            Match {
                in_dir: vec![base.to_string_lossy().to_string()],
                glob: vec!["*.txt".into()],
                ..Match::default()
            },
            vec![Step::Move(MoveStep { to: "/tmp".into() })],
        );
        assert!(rule_matches(&r, &file));
        let outside = tempdir().unwrap();
        let other = outside.path().join("b.txt");
        fs::write(&other, "hi").unwrap();
        assert!(!rule_matches(&r, &other));
    }

    #[test]
    fn source_domain_substring_ci() {
        let domains = vec!["somesite.com".to_string()];
        assert!(source_domain_matches(
            &domains,
            Some("https://www.SomeSite.com/a/b")
        ));
        assert!(!source_domain_matches(&domains, Some("https://other.org/x")));
        assert!(!source_domain_matches(&domains, None));
    }

    #[test]
    fn first_line_equals_and_binary_rejected() {
        let dir = tempdir().unwrap();
        let text = dir.path().join("a.txt");
        fs::write(&text, "#SOUP_AUTO_DESOUPIFY\nrest\n").unwrap();
        assert_eq!(
            read_first_line(&text).as_deref(),
            Some("#SOUP_AUTO_DESOUPIFY")
        );

        let binary = dir.path().join("b.bin");
        fs::write(&binary, b"\x00\x01\x02").unwrap();
        assert_eq!(read_first_line(&binary), None);
    }

    #[test]
    fn first_line_predicate_end_to_end() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("c.txt");
        fs::write(&file, "#SOUP_AUTO_DESOUPIFY\nmore").unwrap();
        let r = rule(
            "sentinel",
            1,
            Match {
                first_line: Some(LineMatch::Equals("#SOUP_AUTO_DESOUPIFY".into())),
                ..Match::default()
            },
            vec![Step::Run(RunStep {
                command: "true __FILE__".into(),
                on_failure: FailurePolicy::Continue,
            })],
        );
        assert!(rule_matches(&r, &file));
    }

    #[test]
    fn pipeline_threads_path_move_then_run() {
        let dir = tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("payload.txt");
        fs::write(&src, "data").unwrap();
        let marker = dir.path().join("ran_on.txt");

        // run step writes the path it received into `marker`
        let steps = vec![
            Step::Move(MoveStep {
                to: dst_dir.to_string_lossy().to_string(),
            }),
            Step::Run(RunStep {
                command: format!("printf %s __FILE__ > {}", marker.display()),
                on_failure: FailurePolicy::Stop,
            }),
        ];
        let produced = ProducedGuard::default();
        execute_pipeline(&steps, &src, &produced).unwrap();

        let moved = dst_dir.join("payload.txt");
        assert!(moved.exists(), "file should be moved");
        assert!(!src.exists(), "source should be gone");
        let recorded = fs::read_to_string(&marker).unwrap();
        // run received the POST-move path
        assert_eq!(recorded.trim_matches(['\'', '\n']), moved.to_string_lossy());
        assert!(produced.recently_produced(&moved));
    }

    #[test]
    fn run_failure_stop_halts_but_continue_proceeds() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("f.txt");
        fs::write(&f, "x").unwrap();
        let produced = ProducedGuard::default();

        // Stop: second step must not run.
        let sentinel = dir.path().join("after_stop.txt");
        let steps = vec![
            Step::Run(RunStep {
                command: "false".into(),
                on_failure: FailurePolicy::Stop,
            }),
            Step::Run(RunStep {
                command: format!("touch {}", sentinel.display()),
                on_failure: FailurePolicy::Stop,
            }),
        ];
        execute_pipeline(&steps, &f, &produced).unwrap();
        assert!(!sentinel.exists());

        // Continue: second step still runs.
        let sentinel2 = dir.path().join("after_continue.txt");
        let steps = vec![
            Step::Run(RunStep {
                command: "false".into(),
                on_failure: FailurePolicy::Continue,
            }),
            Step::Run(RunStep {
                command: format!("touch {}", sentinel2.display()),
                on_failure: FailurePolicy::Stop,
            }),
        ];
        execute_pipeline(&steps, &f, &produced).unwrap();
        assert!(sentinel2.exists());
    }

    #[test]
    fn selection_seniority_then_order() {
        let m = || Match {
            glob: vec!["*.md".into()],
            ..Match::default()
        };
        let cfg = Config {
            rules: vec![
                rule("low", 1, m(), vec![Step::Move(MoveStep { to: "/a".into() })]),
                rule("high", 9, m(), vec![Step::Move(MoveStep { to: "/b".into() })]),
                rule("high2", 9, m(), vec![Step::Move(MoveStep { to: "/c".into() })]),
            ],
            ..Config::default()
        };
        // emulate the selection used in process_path
        let path = Path::new("/x/readme.md");
        let mut winners: Vec<(usize, &Rule)> = cfg
            .rules
            .iter()
            .enumerate()
            .filter(|(_, r)| r.enabled && !r.guard && rule_matches(r, path))
            .collect();
        winners.sort_by(|a, b| b.1.seniority.cmp(&a.1.seniority).then(a.0.cmp(&b.0)));
        assert_eq!(winners[0].1.name, "high"); // higher seniority, earlier index breaks 9-9 tie
    }

    #[test]
    fn guard_blocks_processing() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("keep.donottouch");
        fs::write(&f, "x").unwrap();
        let guard = Rule {
            id: new_rule_id(),
            name: "hands-off".into(),
            enabled: true,
            seniority: 1,
            guard: true,
            match_: Match {
                glob: vec!["*.donottouch".into(), "*.dontyoudare".into()],
                ..Match::default()
            },
            steps: vec![],
        };
        assert!(rule_matches(&guard, &f));
        validate_rule(&guard).unwrap();
    }

    #[test]
    fn validate_rejects_guard_with_steps_and_empty_pipeline() {
        let bad_guard = Rule {
            id: new_rule_id(),
            name: "g".into(),
            enabled: true,
            seniority: 1,
            guard: true,
            match_: Match {
                glob: vec!["*.x".into()],
                ..Match::default()
            },
            steps: vec![Step::Move(MoveStep { to: "/tmp".into() })],
        };
        assert!(validate_rule(&bad_guard).is_err());

        let empty = rule(
            "empty",
            1,
            Match {
                glob: vec!["*.x".into()],
                ..Match::default()
            },
            vec![],
        );
        assert!(validate_rule(&empty).is_err());
    }

    #[test]
    fn shell_quote_escapes_spaces_and_quotes() {
        assert_eq!(shell_quote("/a b/c.txt"), "'/a b/c.txt'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn migrate_legacy_translates_cli_and_watch_rules() {
        let legacy = serde_json::json!({
            "enabled": true,
            "settings": {"log_level": "INFO", "log_file": "~/log"},
            "rules": [
                {"id":"OLD1","name":"move soup","pattern":"*.soup.md","action":"move",
                 "destination":"~/.soupify/to_desoupify","enabled":true,"seniority":3}
            ],
            "watch_rules": [{
                "name":"Downloads Drive Organizer",
                "watch_directory":"~/Downloads/drive",
                "enabled":true,
                "redirect_domains":["claude.ai"],
                "redirect_destination":"tmp",
                "domain_rules":{"claude":{"domain":"claude.ai","extensions":[".md"],"destination":"~/dev/output/Claude"}},
                "type_rules":{"video":{"extensions":[".mp4"],"destination":"vid"}}
            }]
        });
        let cfg = migrate_legacy(&legacy).unwrap();
        // 1 cli + 1 domain + 1 redirect + 1 type
        assert_eq!(cfg.rules.len(), 4);
        assert!(cfg.watch_directories.contains(&"~/Downloads/drive".to_string()));

        let cli = cfg.rules.iter().find(|r| r.name == "move soup").unwrap();
        assert_eq!(cli.match_.glob, vec!["*.soup.md".to_string()]);
        assert!(matches!(cli.steps[0], Step::Move(_)));

        let domain = cfg
            .rules
            .iter()
            .find(|r| r.name.contains("domain claude"))
            .unwrap();
        assert_eq!(domain.match_.source_domain, vec!["claude.ai".to_string()]);
        assert_eq!(domain.match_.ext, vec![".md".to_string()]);

        let type_rule = cfg.rules.iter().find(|r| r.name.contains("type video")).unwrap();
        assert_eq!(type_rule.match_.ext, vec![".mp4".to_string()]);
        // relative type destination resolved under the watch dir
        if let Step::Move(m) = &type_rule.steps[0] {
            assert!(m.to.ends_with("/Downloads/drive/vid") || m.to.ends_with("Downloads/drive/vid"));
        } else {
            panic!("expected move");
        }
    }

    #[test]
    fn validate_config_detects_duplicates() {
        let mk = || {
            rule(
                "dup",
                1,
                Match {
                    glob: vec!["*.x".into()],
                    ..Match::default()
                },
                vec![Step::Move(MoveStep { to: "/tmp".into() })],
            )
        };
        let cfg = Config {
            rules: vec![mk(), mk()],
            ..Config::default()
        };
        assert!(validate_config(&cfg).is_err());
    }
}
