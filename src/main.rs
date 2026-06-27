use anyhow::{Context, Result, anyhow};
use clap::{Args, Parser, Subcommand, ValueEnum};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use plist::Value;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;
use uuid::Uuid;

const FILE_PLACEHOLDER: &str = "__FILE__";
const LEGACY_CONFIG: &str = ".hazel_replacement/config.yaml";

#[derive(Parser, Debug)]
#[command(name = "sharktopus")]
#[command(about = "Automatic file organization service")]
struct Cli {
    #[command(subcommand)]
    command: CommandKind,
}

#[derive(Subcommand, Debug)]
enum CommandKind {
    AddRule(AddRuleArgs),
    RemoveRule(RemoveRuleArgs),
    ToggleRule(ToggleRuleArgs),
    ListRules(ListRulesArgs),
    Toggle(ToggleArgs),
    Rules,
    Status,
    Run,
    Migrate,
}

#[derive(Args, Debug)]
struct AddRuleArgs {
    #[arg(long)]
    name: String,
    #[arg(long)]
    pattern: String,
    #[arg(long)]
    action: Action,
    #[arg(long)]
    destination: Option<String>,
    #[arg(long)]
    command: Option<String>,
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
    #[arg(long)]
    pattern: Option<String>,
}

#[derive(Args, Debug)]
struct ToggleArgs {
    #[arg(long, conflicts_with = "disable")]
    enable: bool,
    #[arg(long)]
    disable: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Action {
    Move,
    Run,
}

impl std::fmt::Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Action::Move => write!(f, "move"),
            Action::Run => write!(f, "run"),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Rule {
    id: String,
    name: String,
    pattern: String,
    action: Action,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    destination: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct TypeRule {
    #[serde(default)]
    extensions: Vec<String>,
    destination: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct DomainRule {
    domain: String,
    #[serde(default)]
    extensions: Vec<String>,
    destination: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct WatchRule {
    name: String,
    watch_directory: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    redirect_domains: Vec<String>,
    #[serde(default)]
    domain_rules: BTreeMap<String, DomainRule>,
    #[serde(default)]
    type_rules: BTreeMap<String, TypeRule>,
    #[serde(default = "default_redirect_destination")]
    redirect_destination: String,
    #[serde(default = "default_source_directories")]
    source_directories: Vec<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, JsonValue>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Settings {
    #[serde(default = "default_log_level")]
    log_level: String,
    #[serde(default = "default_log_file")]
    log_file: String,
    #[serde(flatten)]
    extra: BTreeMap<String, JsonValue>,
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
    rules: Vec<Rule>,
    #[serde(default)]
    watch_rules: Vec<WatchRule>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            settings: Settings::default(),
            rules: Vec::new(),
            watch_rules: Vec::new(),
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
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
        CommandKind::Migrate => migrate(),
    }
}

fn add_rule(args: AddRuleArgs) -> Result<()> {
    let mut config = load_or_migrate_config()?;

    if config.rules.iter().any(|rule| rule.name == args.name) {
        return Err(anyhow!("rule named '{}' already exists", args.name));
    }

    if args.action == Action::Move && args.destination.is_none() {
        return Err(anyhow!("--destination is required for move rules"));
    }

    if args.action == Action::Run && args.command.is_none() {
        return Err(anyhow!("--command is required for run rules"));
    }

    let rule = Rule {
        id: new_rule_id(),
        name: args.name,
        pattern: args.pattern,
        action: args.action,
        enabled: true,
        destination: args.destination,
        command: args.command,
    };
    println!("Added rule '{}' ({})", rule.name, rule.id);
    config.rules.push(rule);
    save_config(&config)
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

    if let Some(pattern) = args.pattern {
        rules.retain(|rule| rule.pattern == pattern || glob_matches(&rule.pattern, &pattern));
    }

    if rules.is_empty() {
        println!("No rules found");
        return Ok(());
    }

    println!(
        "Sharktopus: {}",
        if config.enabled {
            "ENABLED"
        } else {
            "DISABLED"
        }
    );
    println!(
        "{:<10} {:<30} {:<20} {:<8} {:<8} Details",
        "ID", "Name", "Pattern", "Action", "Enabled"
    );
    println!("{}", "-".repeat(100));

    for rule in rules {
        let details = match rule.action {
            Action::Move => rule.destination.as_deref().unwrap_or(""),
            Action::Run => rule.command.as_deref().unwrap_or(""),
        };
        println!(
            "{:<10} {:<30} {:<20} {:<8} {:<8} {}",
            rule.id,
            rule.name,
            rule.pattern,
            rule.action,
            if rule.enabled { "Yes" } else { "No" },
            details
        );
    }

    Ok(())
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
        if config.enabled {
            "enabled"
        } else {
            "disabled"
        }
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
        if config.enabled {
            "ENABLED"
        } else {
            "DISABLED"
        }
    );
    println!("  CLI rules: {}", config.rules.len());
    println!("  Watch rules: {}", config.watch_rules.len());
    println!("  Config: {}", config_path().display());
    Ok(())
}

fn run_service() -> Result<()> {
    let config = load_or_migrate_config()?;

    if !config.enabled {
        println!("Sharktopus is globally disabled; no rules will be applied.");
        return Ok(());
    }

    create_rule_directories(&config)?;
    process_existing_files(&config)?;

    let watch_dirs = watch_directories(&config);
    if watch_dirs.is_empty() {
        return Err(anyhow!("no watch directories configured"));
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
                        if path.is_file() {
                            process_file(&config, &path)?;
                        }
                    }
                }
            }
            Ok(Err(error)) => eprintln!("watch error: {error}"),
            Err(error) => return Err(anyhow!("watch channel closed: {error}")),
        }
    }
}

fn migrate() -> Result<()> {
    let config_path = config_path();
    if config_path.exists() {
        println!("Config already exists at {}", config_path.display());
        return Ok(());
    }

    let legacy_path = legacy_config_path();
    if !legacy_path.exists() {
        save_config(&Config::default())?;
        println!("Created fresh config at {}", config_path.display());
        return Ok(());
    }

    let legacy = fs::read_to_string(&legacy_path)
        .with_context(|| format!("failed to read {}", legacy_path.display()))?;
    let yaml: serde_json::Value = serde_yaml_compat(&legacy)?;
    let mut config = Config::default();

    if let Some(settings) = yaml.get("settings") {
        config.settings =
            serde_json::from_value(settings.clone()).context("invalid legacy settings")?;
    }

    if let Some(watch_rules) = yaml.get("watch_rules") {
        config.watch_rules =
            serde_json::from_value(watch_rules.clone()).context("invalid legacy watch_rules")?;
    }

    save_config(&config)?;
    println!("Migrated legacy config to {}", config_path.display());
    println!("  Watch rules: {}", config.watch_rules.len());
    Ok(())
}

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
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("invalid config path"))?;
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

fn legacy_config_path() -> PathBuf {
    dirs::home_dir()
        .expect("home directory is required")
        .join(LEGACY_CONFIG)
}

fn watch_directories(config: &Config) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = config
        .watch_rules
        .iter()
        .filter(|rule| rule.enabled)
        .map(|rule| expand_path(&rule.watch_directory))
        .collect();

    if dirs.is_empty() && config.rules.iter().any(|rule| rule.enabled) {
        if let Some(home) = dirs::home_dir() {
            dirs.push(home.join("Downloads"));
        }
    }

    dirs
}

fn process_existing_files(config: &Config) -> Result<()> {
    for rule in config.watch_rules.iter().filter(|rule| rule.enabled) {
        let watch_dir = expand_path(&rule.watch_directory);
        for source in &rule.source_directories {
            let scan_dir = if source == "." {
                watch_dir.clone()
            } else {
                watch_dir.join(source)
            };
            if !scan_dir.exists() {
                continue;
            }

            for entry in fs::read_dir(&scan_dir)
                .with_context(|| format!("failed to read {}", scan_dir.display()))?
            {
                let path = entry?.path();
                if path.is_file() {
                    process_file(config, &path)?;
                }
            }
        }
    }
    Ok(())
}

fn process_file(config: &Config, path: &Path) -> Result<()> {
    if !is_candidate_file(path) {
        return Ok(());
    }

    std::thread::sleep(Duration::from_millis(250));
    if !is_candidate_file(path) {
        return Ok(());
    }

    for rule in config.rules.iter().filter(|rule| rule.enabled) {
        if rule_matches_path(rule, path) {
            return execute_rule(rule, path);
        }
    }

    if let Some(watch_rule) = matching_watch_rule(config, path) {
        process_watch_rule(watch_rule, path)?;
    }

    Ok(())
}

fn process_watch_rule(rule: &WatchRule, path: &Path) -> Result<()> {
    let ext = file_ext(path);
    let watch_dir = expand_path(&rule.watch_directory);

    if let Some(source) = download_source(path) {
        let source_lower = source.to_lowercase();

        for domain_rule in rule.domain_rules.values() {
            if source_lower.contains(&domain_rule.domain.to_lowercase())
                && (domain_rule.extensions.is_empty()
                    || domain_rule
                        .extensions
                        .iter()
                        .any(|item| item.eq_ignore_ascii_case(&ext)))
            {
                let destination = resolve_destination(&watch_dir, &domain_rule.destination);
                move_file(path, &destination)?;
                return Ok(());
            }
        }

        if rule
            .redirect_domains
            .iter()
            .any(|domain| source_lower.contains(&domain.to_lowercase()))
        {
            move_file(path, &watch_dir.join(&rule.redirect_destination))?;
            return Ok(());
        }
    }

    for type_rule in rule.type_rules.values() {
        if type_rule
            .extensions
            .iter()
            .any(|item| item.eq_ignore_ascii_case(&ext))
        {
            let destination = resolve_destination(&watch_dir, &type_rule.destination);
            move_file(path, &destination)?;
            return Ok(());
        }
    }

    Ok(())
}

fn execute_rule(rule: &Rule, path: &Path) -> Result<()> {
    match rule.action {
        Action::Move => {
            let destination = rule
                .destination
                .as_ref()
                .ok_or_else(|| anyhow!("move rule '{}' has no destination", rule.name))?;
            move_file(path, &expand_path(destination))
        }
        Action::Run => {
            let command = rule
                .command
                .as_ref()
                .ok_or_else(|| anyhow!("run rule '{}' has no command", rule.name))?;
            run_command(command, path)
        }
    }
}

fn run_command(command: &str, path: &Path) -> Result<()> {
    let path_text = path.to_string_lossy();
    let command = if command.contains(FILE_PLACEHOLDER) {
        command.replace(FILE_PLACEHOLDER, &path_text)
    } else {
        format!("{command} {path_text}")
    };

    let status = Command::new("sh")
        .arg("-c")
        .arg(&command)
        .status()
        .with_context(|| format!("failed to run command: {command}"))?;

    if !status.success() {
        return Err(anyhow!("command failed with status {status}: {command}"));
    }

    Ok(())
}

fn move_file(path: &Path, destination_dir: &Path) -> Result<()> {
    fs::create_dir_all(destination_dir)
        .with_context(|| format!("failed to create {}", destination_dir.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("invalid source path"))?;
    let destination = unique_destination(destination_dir, file_name);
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
    Ok(())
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

fn matching_watch_rule<'a>(config: &'a Config, path: &Path) -> Option<&'a WatchRule> {
    config
        .watch_rules
        .iter()
        .filter(|rule| rule.enabled)
        .find(|rule| {
            let watch_dir = expand_path(&rule.watch_directory);
            rule.source_directories.iter().any(|source| {
                let allowed = if source == "." {
                    watch_dir.clone()
                } else {
                    watch_dir.join(source)
                };
                path.parent() == Some(allowed.as_path())
            })
        })
}

fn rule_matches_path(rule: &Rule, path: &Path) -> bool {
    let name = match path.file_name().and_then(|name| name.to_str()) {
        Some(name) => name,
        None => return false,
    };
    glob_matches(&rule.pattern, name)
}

fn glob_matches(pattern: &str, value: &str) -> bool {
    fnmatch_regex::glob_to_regex(pattern)
        .map(|regex| regex.is_match(value))
        .unwrap_or(false)
}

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

fn create_rule_directories(config: &Config) -> Result<()> {
    for rule in config.rules.iter().filter(|rule| rule.enabled) {
        if rule.action == Action::Move {
            if let Some(destination) = &rule.destination {
                fs::create_dir_all(expand_path(destination))?;
            }
        }
    }

    for rule in config.watch_rules.iter().filter(|rule| rule.enabled) {
        let watch_dir = expand_path(&rule.watch_directory);
        fs::create_dir_all(&watch_dir)?;
        fs::create_dir_all(watch_dir.join(&rule.redirect_destination))?;

        for domain_rule in rule.domain_rules.values() {
            fs::create_dir_all(resolve_destination(&watch_dir, &domain_rule.destination))?;
        }

        for type_rule in rule.type_rules.values() {
            fs::create_dir_all(resolve_destination(&watch_dir, &type_rule.destination))?;
        }
    }

    Ok(())
}

fn resolve_destination(watch_dir: &Path, destination: &str) -> PathBuf {
    let expanded = expand_path(destination);
    if expanded.is_absolute() {
        expanded
    } else {
        watch_dir.join(expanded)
    }
}

fn expand_path(path: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(path).to_string())
}

fn file_ext(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{ext}").to_lowercase())
        .unwrap_or_default()
}

fn download_source(path: &Path) -> Option<String> {
    let data = xattr::get(path, "com.apple.metadata:kMDItemWhereFroms")
        .ok()
        .flatten()?;
    let value = Value::from_reader(Cursor::new(data)).ok()?;
    match value {
        Value::Array(values) => values.into_iter().find_map(|value| match value {
            Value::String(text) => Some(text),
            _ => None,
        }),
        Value::String(text) => Some(text),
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

fn serde_yaml_compat(input: &str) -> Result<serde_json::Value> {
    let yaml: serde_yaml::Value =
        serde_yaml::from_str(input).context("failed to parse legacy YAML")?;
    serde_json::to_value(yaml).context("failed to convert legacy YAML")
}

fn default_true() -> bool {
    true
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

fn default_redirect_destination() -> String {
    "tmp".to_string()
}

fn default_source_directories() -> Vec<String> {
    vec![".".to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn glob_matching_supports_soup_md() {
        let rule = Rule {
            id: "ABC123".to_string(),
            name: "soup".to_string(),
            pattern: "*.soup.md".to_string(),
            action: Action::Move,
            enabled: true,
            destination: Some("/tmp".to_string()),
            command: None,
        };

        assert!(rule_matches_path(&rule, Path::new("example.soup.md")));
        assert!(!rule_matches_path(&rule, Path::new("example.md")));
    }

    #[test]
    fn config_round_trips() {
        let config = Config {
            rules: vec![Rule {
                id: "ABC123".to_string(),
                name: "move soupified".to_string(),
                pattern: "*.soup.md".to_string(),
                action: Action::Move,
                enabled: true,
                destination: Some("/tmp/soup".to_string()),
                command: None,
            }],
            ..Config::default()
        };

        let json = serde_json::to_string(&config).unwrap();
        let parsed: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, config);
    }

    #[test]
    fn move_file_uses_unique_destination() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("file.txt");
        let destination = dir.path().join("dest");
        fs::create_dir_all(&destination).unwrap();
        fs::write(&source, "new").unwrap();
        fs::write(destination.join("file.txt"), "old").unwrap();

        move_file(&source, &destination).unwrap();

        assert!(destination.join("file.txt").exists());
        assert!(destination.join("file_1.txt").exists());
        assert!(!source.exists());
    }

    #[test]
    fn run_command_appends_file_when_placeholder_absent() {
        let dir = tempdir().unwrap();
        let input = dir.path().join("input.txt");
        let output = dir.path().join("output.txt");
        fs::write(&input, "test").unwrap();

        run_command(&format!("printf %s > {}", output.display()), &input).unwrap();

        assert_eq!(fs::read_to_string(output).unwrap(), input.to_string_lossy());
    }

    #[test]
    fn run_command_replaces_file_placeholder() {
        let dir = tempdir().unwrap();
        let input = dir.path().join("input.txt");
        let output = dir.path().join("output.txt");
        fs::write(&input, "test").unwrap();

        run_command(
            &format!("printf %s {FILE_PLACEHOLDER} > {}", output.display()),
            &input,
        )
        .unwrap();

        assert_eq!(fs::read_to_string(output).unwrap(), input.to_string_lossy());
    }

    #[test]
    fn parses_migrated_config_shape() {
        let json = r#"
        {
          "enabled": true,
          "settings": {"log_level": "INFO", "log_file": "~/log", "poll_interval": 1},
          "rules": [],
          "watch_rules": [{
            "name": "Downloads Drive Organizer",
            "watch_directory": "~/Downloads/drive",
            "enabled": true,
            "redirect_domains": ["example.com"],
            "domain_rules": {"docs": {"domain": "docs.example", "extensions": [".md"], "destination": "~/docs"}},
            "type_rules": {"video": {"extensions": [".mp4"], "destination": "vid"}},
            "redirect_destination": "tmp"
          }]
        }
        "#;

        let config: Config = serde_json::from_str(json).unwrap();
        assert_eq!(config.watch_rules.len(), 1);
        assert_eq!(config.watch_rules[0].source_directories, vec!["."]);
        assert_eq!(config.watch_rules[0].type_rules["video"].destination, "vid");
    }
}
