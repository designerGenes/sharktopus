# Sharktopus

Sharktopus is a rule-driven file automation service. It replaces the old Hazel Replacement implementation with a fresh Rust/Cargo project.

## Install

```bash
cargo install --path /Users/jadennation/dev/01_active_projects/sharktopus --root /Users/jadennation/.local --force
```

Cargo installs `sharktopus` into `/Users/jadennation/.local/bin`, which should be on your `PATH`.

If you want the short `sp` command, define it as a shell alias outside Cargo.

## Config

Rules live at:

```text
~/.config/sharktopus/rules.json
```

If the old config exists at `~/.hazel_replacement/config.yaml`, run:

```bash
sharktopus migrate
```

## Commands

```bash
sharktopus add-rule --name "move soupified files" --pattern "*.soup.md" --action move --destination "/path/to/destination"
sharktopus add-rule --name "auto-desoupify" --pattern "*.soup.md" --action run --command "soupify -d __FILE__"
sharktopus remove-rule --name "move soupified files"
sharktopus remove-rule --id 123ABC
sharktopus toggle-rule --name "auto-desoupify" --enable
sharktopus toggle-rule --name "auto-desoupify"
sharktopus list-rules
sharktopus list-rules --enabled
sharktopus list-rules --pattern "*.soup.md"
sharktopus toggle
sharktopus rules
sharktopus status
sharktopus run
```

Run rules append the matched file path to the command unless `__FILE__` is present, in which case Sharktopus replaces the placeholder.
