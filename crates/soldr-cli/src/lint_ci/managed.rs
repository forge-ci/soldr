//! Keep consumer entrypoints on Soldr's managed compiler and test defaults (#5939).
use super::canonical_tokens::words;
use super::model::{Finding, Severity};
use super::registry::CiRule;
use super::scan::ScannedFile;
use soldr_core::core::env::EnvKey;
use soldr_core::core::env_flag::{flag_value, is_off_value};

pub(super) struct ManagedDefaults;

#[derive(Clone, Copy)]
enum Override {
    Jobs,
    Frontend,
    Cache,
    Serial,
}

impl Override {
    fn label(self) -> &'static str {
        match self {
            Self::Jobs => "compiler job count",
            Self::Frontend => "frontend width",
            Self::Cache => "compiler cache bypass",
            Self::Serial => "blanket serial tests",
        }
    }
}

fn frontend(flags: &str) -> bool {
    let mut prev = "";
    for word in flags
        .split(|c: char| c.is_whitespace() || c == '\x1f')
        .filter(|s| !s.is_empty())
    {
        let key = word.split('=').next().unwrap_or_default();
        if matches!(key, "-Zthreads" | "--jobs-frontend") || (prev == "-Z" && key == "threads") {
            return true;
        }
        prev = word;
    }
    false
}

fn wrapper(value: &str) -> Option<Override> {
    let name = value.rsplit(['/', '\\']).next().unwrap_or_default();
    (!matches!(name, "soldr" | "soldr.exe" | "zccache" | "zccache.exe") && !value.contains('$'))
        .then_some(Override::Cache)
}

fn assignment(key: &str, value: &str) -> Option<Override> {
    let key = key
        .trim()
        .trim_matches(['"', '\''])
        .trim_start_matches("$env:");
    let value = value.trim().trim_matches(['"', '\'']);
    if value == "$null" {
        return None;
    }
    match EnvKey::from_name(key) {
        Some(EnvKey::CargoBuildJobs | EnvKey::SoldrJobs | EnvKey::ZccacheMaxParallelCompiles) => {
            Some(Override::Jobs)
        }
        Some(EnvKey::ZccacheFrontendJobs) => Some(Override::Frontend),
        Some(EnvKey::ZccacheDisable) if flag_value(value) || value.contains('$') => {
            Some(Override::Cache)
        }
        Some(
            EnvKey::SoldrCacheEnabled | EnvKey::SoldrNativeCache | EnvKey::SoldrBuildCacheMode,
        ) if is_off_value(value) => Some(Override::Cache),
        Some(EnvKey::RustcWrapper | EnvKey::RustcWorkspaceWrapper | EnvKey::SoldrRustcWrapper) => {
            wrapper(value)
        }
        Some(EnvKey::NextestTestThreads | EnvKey::SoldrNextestMaxThreads) if value == "1" => {
            Some(Override::Serial)
        }
        _ => match key {
            "RUST_TEST_THREADS" if value == "1" => Some(Override::Serial),
            "native-cache" if is_off_value(value) => Some(Override::Cache),
            "CARGO_BUILD_RUSTC_WRAPPER" | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER" => wrapper(value),
            "RUSTFLAGS" => frontend(value).then_some(Override::Frontend),
            _ if key.starts_with("CARGO_") && key.ends_with("_RUSTFLAGS") => {
                frontend(value).then_some(Override::Frontend)
            }
            _ => None,
        },
    }
}

fn command(args: &[&str]) -> Option<Override> {
    let head = *args.first()?;
    if matches!(
        head,
        "echo" | "printf" | "print" | "grep" | "rg" | "git" | "unset"
    ) && !args.iter().any(|a| a.contains("GITHUB_ENV"))
    {
        return None;
    }
    if matches!(head, "sh" | "bash" | "zsh" | "pwsh" | "powershell")
        && args
            .get(1)
            .is_some_and(|s| matches!(*s, "-c" | "-lc" | "-Command"))
    {
        return shell(args.get(2)?);
    }
    let mut compiler = false;
    let mut nextest = false;
    let mut serial = false;
    let mut scoped = false;
    for (i, &arg) in args.iter().enumerate() {
        let next = args.get(i + 1).copied().unwrap_or_default();
        if let Some((key, value)) = arg.split_once('=') {
            if let Some(hit) = assignment(key, value) {
                return Some(hit);
            }
        } else if next == "=" {
            if let Some(hit) = assignment(arg, args.get(i + 2).copied().unwrap_or_default()) {
                return Some(hit);
            }
        }
        let name = arg
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .trim_end_matches(".exe");
        if matches!(name, "soldr" | "cargo" | "rustc" | "$SOLDR" | "$CARGO") {
            compiler = true;
        }
        if !compiler {
            continue;
        }
        if arg == "--" && args[..i].contains(&"run") && !nextest {
            break;
        }
        nextest |= arg == "nextest";
        let (key, value) = arg.split_once('=').unwrap_or((arg, next));
        if key == "--jobs" {
            return Some(Override::Jobs);
        }
        if let Some(width) = arg.strip_prefix("-j") {
            let width = width.trim_start_matches('=');
            let width = if width.is_empty() { next } else { width };
            if nextest {
                serial |= width == "1";
            } else if width.starts_with(['$', '-', '{', '%'])
                || width.parse::<usize>().is_ok()
                || arg == "-j"
            {
                return Some(Override::Jobs);
            }
        }
        if key.strip_prefix("--") == Some("no-cache")
            && !arg.split_once('=').is_some_and(|(_, v)| is_off_value(v))
        {
            return Some(Override::Cache);
        }
        if key == "--config"
            && value
                .split_once('=')
                .is_some_and(|(k, _)| k.trim() == "build.jobs")
        {
            return Some(Override::Jobs);
        }
        if frontend(arg) || (arg == "-Z" && next.starts_with("threads=")) {
            return Some(Override::Frontend);
        }
        serial |= key == "--test-threads" && value == "1";
        scoped |= matches!(key, "--exact" | "--test" | "--bin")
            || (matches!(key, "-E" | "--filter-expr") && !value.is_empty() && value != "all()");
    }
    (serial && !scoped).then_some(Override::Serial)
}

fn shell(text: &str) -> Option<Override> {
    let tokens = words(text);
    let args: Vec<_> = tokens.iter().map(|w| w.value.as_str()).collect();
    args.split(|s| matches!(*s, ";" | "&" | "|" | ")"))
        .find_map(command)
}

fn python_env(text: &str) -> Option<Override> {
    let text = text.trim();
    let (key, value) = if let Some((left, right)) = text
        .split_once(']')
        .and_then(|(left, rest)| Some((left, rest.trim().strip_prefix('=')?.trim())))
        .filter(|(_, v)| !v.starts_with('='))
    {
        (left.rsplit_once('[')?.1, right)
    } else if let Some((_, call)) = text
        .split_once(".setdefault(")
        .or_else(|| text.split_once("DockerEnvVar("))
        .or_else(|| text.split_once(".set_key("))
    {
        call.trim_end_matches([')', ',']).split_once(',')?
    } else {
        let (left, right) = text.split_once(':')?;
        let key = left.rsplit_once('{').map_or(left, |(_, k)| k).trim();
        if !key.starts_with(['\'', '"']) && !key.starts_with("EnvKey.") {
            return None;
        }
        (key, right)
    };
    let key = key
        .trim()
        .trim_start_matches("EnvKey.")
        .trim_end_matches(".value");
    assignment(key, value.trim().trim_end_matches(','))
}

fn yaml_env(text: &str) -> Option<Override> {
    let text = text.trim();
    let text = text
        .strip_prefix("env:")
        .or_else(|| text.strip_prefix("with:"))
        .unwrap_or(text);
    text.trim()
        .trim_matches(['{', '}'])
        .split(',')
        .find_map(|entry| {
            let (key, value) = entry.split_once(':')?;
            assignment(key, value)
        })
}

fn config_value(section: &str, key: &str, item: &toml_edit::Item) -> Option<Override> {
    let value = item.get("value").unwrap_or(item);
    let text = if let Some(array) = value.as_array() {
        array
            .iter()
            .filter_map(toml_edit::Value::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string())
    };
    match (section, key) {
        ("build", "jobs") => Some(Override::Jobs),
        ("build", "rustc-wrapper" | "rustc-workspace-wrapper") => wrapper(text.trim()),
        ("build" | "target" | "profile", "rustflags") => {
            frontend(&text).then_some(Override::Frontend)
        }
        ("env", _) => assignment(key, &text),
        ("alias", _) => shell(&format!("cargo {text}")),
        ("profile", "test-threads") if value.as_integer() == Some(1) => Some(Override::Serial),
        _ => None,
    }
}

fn config(source: &str, report: &mut impl FnMut(u32, Override)) {
    let Ok(doc) = toml_edit::Document::parse(source) else {
        return;
    };
    for (name, item) in doc.as_table() {
        let Some(table) = item.as_table_like() else {
            continue;
        };
        let tables: Vec<_> = if matches!(name, "target" | "profile") {
            table
                .iter()
                .filter_map(|(_, v)| v.as_table_like())
                .collect()
        } else {
            vec![table]
        };
        for table in tables {
            for (key, item) in table.iter() {
                if let Some(hit) = config_value(name, key, item) {
                    let offset = item.span().map_or(0, |span| span.start);
                    report(1 + source[..offset].matches('\n').count() as u32, hit);
                }
            }
        }
    }
}

impl CiRule for ManagedDefaults {
    fn id(&self) -> &'static str {
        "managed-build-defaults"
    }

    fn check(&self, files: &[ScannedFile]) -> Vec<Finding> {
        let mut findings = Vec::new();
        for file in files {
            let mut report = |line, hit: Override| {
                findings.push(Finding {
                    rule: self.id().into(),
                    severity: Severity::Error,
                    file: file.rel_path.clone(),
                    line,
                    tool: "soldr".into(),
                    target: hit.label().into(),
                    recommendation: "remove the override to use managed caching and parallelism"
                        .into(),
                })
            };
            if let Some(source) = &file.config_source {
                config(source, &mut report);
                continue;
            }
            for line in &file.lines {
                if line.is_comment {
                    continue;
                }
                let text = line.original.trim();
                let hit = if !line.is_command {
                    yaml_env(text)
                } else if file.python {
                    python_env(text)
                } else if file.rel_path.ends_with(".toml") {
                    text.split_once('=')
                        .and_then(|(key, value)| match key.trim() {
                            "cmd" | "command" | "run" => {
                                shell(value.trim().trim_matches(['\'', '"']))
                            }
                            _ => assignment(key, value),
                        })
                } else {
                    let text = text
                        .trim_start_matches("- ")
                        .strip_prefix("run:")
                        .map_or(text, |s| s.trim().trim_matches(['\'', '"']));
                    if file.rel_path.ends_with(".yml") || file.rel_path.ends_with(".yaml") {
                        yaml_env(text).or_else(|| shell(text))
                    } else {
                        shell(text)
                    }
                };
                if let Some(hit) = hit {
                    report(line.line, hit);
                }
            }
            for line in &file.python_commands {
                if let Some(hit) = shell(&line.original) {
                    report(line.line, hit);
                }
            }
        }
        findings
    }
}
