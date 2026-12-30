//! Keep consumer entrypoints on Soldr's managed compiler and test defaults (#5939).
use super::canonical_tokens::{shell_words, Word};
use super::model::{Finding, Severity};
use super::registry::CiRule;
use super::scan::ScannedFile;
use soldr_core::core::env::EnvKey;
use soldr_core::core::env_flag::{flag_value, is_off_value};
use soldr_core::core::NormalizedPath;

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
        ) if cache_off(value) => Some(Override::Cache),
        Some(EnvKey::RustcWrapper | EnvKey::RustcWorkspaceWrapper | EnvKey::SoldrRustcWrapper) => {
            wrapper(value)
        }
        Some(EnvKey::NextestTestThreads | EnvKey::SoldrNextestMaxThreads) if value == "1" => {
            Some(Override::Serial)
        }
        _ => match key {
            "RUST_TEST_THREADS" if value == "1" => Some(Override::Serial),
            "native-cache" if cache_off(value) => Some(Override::Cache),
            "CARGO_BUILD_RUSTC_WRAPPER" | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER" => wrapper(value),
            "RUSTFLAGS" => frontend(value).then_some(Override::Frontend),
            _ if key.starts_with("CARGO_") && key.ends_with("_RUSTFLAGS") => {
                frontend(value).then_some(Override::Frontend)
            }
            _ => None,
        },
    }
}

// Recognize the result arms of an Actions conditional, excluding comparisons.
fn cache_off(value: &str) -> bool {
    is_off_value(value)
        || (value.contains("${{")
            && value.split("||").any(|arm| {
                let result = arm
                    .rsplit("&&")
                    .next()
                    .unwrap_or_default()
                    .trim_matches(|c: char| c.is_whitespace() || "(){}$'\"".contains(c));
                is_off_value(result)
            }))
}

fn github_printf(args: &[&str]) -> Option<Override> {
    let (format, values) = args.split_first()?;
    // Literal decimal and string conversions both consume one argument.
    let format = format
        .replace("%d", "%s")
        .replace("%i", "%s")
        .replace("%u", "%s");
    let mut values = values.iter().take_while(|v| !v.starts_with('>')).peekable();
    let mut rendered = String::new();
    loop {
        let mut chunks = format.split("%s");
        rendered.push_str(chunks.next()?);
        for chunk in chunks {
            rendered.push_str(values.next().copied().unwrap_or_default());
            rendered.push_str(chunk);
        }
        if !format.contains("%s") || values.peek().is_none() {
            break;
        }
    }
    rendered
        .replace("\\n", "\n")
        .replace("\\r", "\r")
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once('=')?;
            assignment(key, value)
        })
}

fn test_scope(args: &[&str]) -> bool {
    let Some(mut at) = args
        .iter()
        .position(|s| matches!(*s, "nextest" | "test" | "ci-test"))
    else {
        return false;
    };
    at += 1;
    if args.get(at) == Some(&"run") {
        at += 1;
    }
    while let Some(&word) = args.get(at) {
        at += 1;
        let (key, inline) = word
            .split_once('=')
            .map_or((word, None), |(k, v)| (k, Some(v)));
        if matches!(
            key,
            "--test" | "--bin" | "-E" | "--filterset" | "--filter-expr"
        ) {
            let value = inline.or_else(|| args.get(at).copied()).unwrap_or_default();
            if !matches!(value.trim(), "" | "all()" | "*" | "/*/") {
                return true;
            }
            at += usize::from(inline.is_none());
        } else if matches!(
            key,
            "--" | "--exact"
                | "--no-fail-fast"
                | "--fail-fast"
                | "--no-run"
                | "--frozen"
                | "--offline"
                | "--no-default-features"
                | "--benches"
                | "--bins"
                | "--examples"
                | "--no-capture"
                | "--nocapture"
                | "--release"
                | "--workspace"
                | "--locked"
                | "--all-targets"
                | "--all-features"
                | "--lib"
                | "--tests"
                | "-q"
                | "-v"
        ) {
            continue;
        } else if key.starts_with('-') {
            // Option arguments such as a profile or package name aren't test filters.
            at += usize::from(
                inline.is_none()
                    && !word.starts_with("-j1")
                    && args.get(at).is_some_and(|v| !v.starts_with('-')),
            );
        } else if !word.is_empty() {
            return true;
        }
    }
    false
}

fn command(args: &[&str]) -> Option<Override> {
    invocation(args, false)
}

fn soldr_test(args: &[&str]) -> bool {
    args.windows(2).any(|w| {
        matches!(
            w[0].rsplit('/').next(),
            Some("soldr" | "$SOLDR" | "soldr.exe")
        ) && matches!(w[1], "test" | "ci-test")
    })
}

fn invocation(args: &[&str], github_env: bool) -> Option<Override> {
    let head = *args.first()?;
    if matches!(
        head,
        "echo" | "printf" | "print" | "grep" | "rg" | "git" | "unset"
    ) && !github_env
    {
        return None;
    }
    if matches!(head, "sh" | "bash" | "zsh" | "pwsh" | "powershell")
        && args
            .get(1)
            .is_some_and(|s| matches!(*s, "-c" | "-lc" | "-Command"))
    {
        return args.get(2)?.replace("\\\n", " ").lines().find_map(shell);
    }
    if head == "printf" {
        return github_printf(&args[1..]);
    }
    if head.eq_ignore_ascii_case("ENV") && args.len() >= 3 && !args[1].contains('=') {
        if let Some(hit) = assignment(args[1], args[2]) {
            return Some(hit);
        }
    }
    let mut compiler = false;
    let mut nextest = soldr_test(args);
    let mut cargo_run = false;
    let mut serial = false;

    for (i, &arg) in args.iter().enumerate() {
        let next = args.get(i + 1).copied().unwrap_or_default();
        let env = arg
            .split_once('=')
            .or_else(|| (next == "=").then(|| (arg, args.get(i + 2).copied().unwrap_or_default())));
        if let Some(hit) = env.and_then(|(k, v)| assignment(k, v)) {
            match hit {
                Override::Serial => serial = true,
                Override::Jobs | Override::Frontend | Override::Cache => return Some(hit),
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
        cargo_run |= arg == "run" && !nextest;
        if arg == "--" && cargo_run {
            break;
        }
        nextest |= arg == "nextest";
        let (key, value) = arg.split_once('=').unwrap_or((arg, next));
        if key == "--jobs" || (nextest && key == "--build-jobs") {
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
        if key == "--config" && value.contains('=') {
            let mut found = None;
            config(value, &mut |_, hit| found = Some(hit));
            if found.is_some() {
                return found;
            }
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
        serial |= nextest && matches!(key, "--nocapture" | "--no-capture");
    }
    (serial && !test_scope(args)).then_some(Override::Serial)
}

fn shell(text: &str) -> Option<Override> {
    let text = text
        .trim_start_matches(['@', '+', '-'])
        .replace("$(SOLDR)", "soldr")
        .replace("$(CARGO)", "cargo");
    // A command substitution is a nested command, not an argv boundary
    // for the outer process. Keep its dollar token as an opaque argument.
    let mut outer = Vec::new();
    let mut current: Vec<Word> = Vec::new();
    for word in shell_words(&text) {
        if !word.quoted
            && word.value == "("
            && current.last().is_some_and(|w| w.value.ends_with('$'))
        {
            outer.push(std::mem::take(&mut current));
        } else if !word.quoted
            && matches!(word.value.as_str(), ";" | "&" | "|" | "(" | ")" | "{" | "}")
        {
            if let Some(hit) = shell_invocation(&current) {
                return Some(hit);
            }
            current.clear();
            if word.value == ")" {
                if let Some(parent) = outer.pop() {
                    current = parent;
                }
            }
        } else {
            current.push(word);
        }
    }
    shell_invocation(&current)
}

fn shell_invocation(tokens: &[Word]) -> Option<Override> {
    let mut args = Vec::new();
    let mut github_env = false;
    let mut here = None;
    let mut words = tokens.iter();
    while let Some(word) = words.next() {
        if !word.quoted && word.value.starts_with(['<', '>', '&']) {
            if let Some(dest) = words.next() {
                if word.value == "<<<" {
                    here = Some(dest.value.as_str());
                }
                github_env |= word.value.contains('>')
                    && matches!(
                        dest.value.as_str(),
                        "$GITHUB_ENV" | "${GITHUB_ENV}" | "$env:GITHUB_ENV"
                    );
            }
        } else {
            args.push(word.value.as_str());
        }
    }
    if let Some(input) = here {
        match args.first().copied() {
            Some("bash" | "sh" | "zsh") => return input.lines().find_map(shell),
            Some("cat") if github_env => {
                return input.lines().find_map(|line| {
                    let (key, value) = line.split_once('=')?;
                    assignment(key, value)
                })
            }
            _ => {}
        }
    }
    invocation(&args, github_env)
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
        ("alias", _) => {
            if let Some(array) = value.as_array() {
                let args: Vec<_> = std::iter::once("cargo")
                    .chain(array.iter().filter_map(toml_edit::Value::as_str))
                    .collect();
                command(&args)
            } else {
                shell(&format!("cargo {text}"))
            }
        }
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

// Keep the declaration's location for suppressions. Only argv used as a command
// or appended to a compiler command is actionable.
fn shell_arrays(
    file: &ScannedFile,
    report: &mut impl FnMut(u32, Override),
) -> std::collections::BTreeSet<u32> {
    let mut declarations = std::collections::BTreeSet::new();
    let mut arrays = std::collections::BTreeMap::new();
    let mut lines = file.lines.iter();
    while let Some(line) = lines.next() {
        if line.is_comment || !line.is_command {
            continue;
        }
        let text = line
            .original
            .trim()
            .trim_start_matches("- ")
            .trim_start_matches("run:")
            .trim();
        if let Some((lhs, rest)) = text.split_once("=(") {
            let name = lhs.split_whitespace().next_back().unwrap_or_default();
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            declarations.insert(line.line);
            let mut body = rest.to_owned();
            while !body.trim_end().ends_with(')') {
                let Some(next) = lines.next() else {
                    break;
                };
                declarations.insert(next.line);
                body.push(' ');
                body.push_str(&next.original);
            }
            if let Some(argv) = body.trim_end().strip_suffix(')') {
                arrays.insert(name, (line.line, argv.to_owned()));
            }
        } else if text.contains("[@]}") {
            let mut expanded = text.to_owned();
            let mut location = None;
            for (name, (start, value)) in &arrays {
                let reference = format!("${{{name}[@]}}");
                if expanded.contains(&reference) {
                    expanded = expanded
                        .replace(&format!("\"{reference}\""), value)
                        .replace(&reference, value);
                    location = Some(if location.is_some() {
                        line.line
                    } else {
                        *start
                    });
                }
            }
            if let Some(start) = location {
                if let Some(hit) = shell(&expanded) {
                    report(start, hit);
                }
            }
        }
    }
    declarations
}

fn launcher(item: &toml_edit::Item, source: &str, report: &mut impl FnMut(u32, Override)) {
    if let Some(table) = item.as_table_like() {
        for (key, value) in table.iter() {
            let line = 1 + source[..value.span().map_or(0, |s| s.start)]
                .matches('\n')
                .count() as u32;
            if matches!(key, "cmd" | "command" | "run") {
                if let Some(script) = value.as_str() {
                    let raw = value
                        .span()
                        .and_then(|span| source.get(span))
                        .unwrap_or_default();
                    let mut offset = 0;
                    for part in script.replace("\\\n", " ").lines() {
                        if part.trim().is_empty() || part.trim_start().starts_with('#') {
                            continue;
                        }
                        let start = raw[offset..].find(part).map(|i| offset + i);
                        if let Some(hit) = shell(part) {
                            let extra = start.map_or(0, |i| raw[..i].matches('\n').count() as u32);
                            report(line + extra, hit);
                        }
                        if let Some(i) = start {
                            offset = i + part.len();
                        }
                    }
                } else if let Some(argv) = value.as_array() {
                    let args: Vec<_> = argv.iter().filter_map(toml_edit::Value::as_str).collect();
                    if let Some(hit) = command(&args) {
                        report(line, hit);
                    }
                }
            } else if let Some(hit) = assignment(key, &value.to_string()) {
                report(line, hit);
            } else {
                launcher(value, source, report);
            }
        }
    } else if let Some(tables) = item.as_array_of_tables() {
        for table in tables {
            launcher(&toml_edit::Item::Table(table.clone()), source, report);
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
                if matches!(file.rel_path.as_str(), "bosn.toml" | "local-gate.toml") {
                    if let Ok(doc) = toml_edit::Document::parse(source.as_str()) {
                        launcher(doc.as_item(), source, &mut report);
                    }
                } else {
                    config(source, &mut report);
                }
                continue;
            }
            for write in &file.writes {
                if let Some(hit) = assignment(&write.key, &write.value) {
                    report(write.line, hit);
                }
            }
            let yaml = file.rel_path.ends_with(".yml") || file.rel_path.ends_with(".yaml");
            let declarations = if file.python {
                Default::default()
            } else {
                shell_arrays(file, &mut report)
            };
            let mut mapping = None;
            for line in &file.lines {
                if file.python
                    || declarations.contains(&line.line)
                    || line.is_comment
                    || line.original.trim().is_empty()
                {
                    continue;
                }
                let text = line.original.trim();
                let hit = if yaml {
                    let indent = line.original.len() - line.original.trim_start().len();
                    if mapping.is_some_and(|level| indent <= level) {
                        mapping = None;
                    }
                    let key = text.trim_start_matches("- ");
                    if key.starts_with("env:") || key.starts_with("with:") {
                        mapping = Some(indent + text.len() - key.len());
                        yaml_env(key)
                    } else if mapping.is_some() {
                        yaml_env(text)
                    } else if line.is_command {
                        shell(
                            key.strip_prefix("run:")
                                .map_or(key, |s| s.trim().trim_matches(['\'', '"'])),
                        )
                    } else {
                        None
                    }
                } else {
                    shell(text)
                };
                if let Some(hit) = hit {
                    report(line.line, hit);
                }
            }
            for line in &file.python_commands {
                let hit = match &line.argv {
                    Some(argv) => command(&argv.iter().map(String::as_str).collect::<Vec<_>>()),
                    None => shell(&line.original),
                };
                if let Some(hit) = hit {
                    report(line.line, hit);
                }
            }
        }
        findings
    }
}

/// Scan literal Cargo configuration paths relative to the consumer checkout.
/// Do not follow dynamic paths, external symlinks or application arguments.
pub(super) fn local_configs<'a>(
    root: &std::path::Path,
    files: impl Iterator<Item = &'a ScannedFile>,
) -> Vec<ScannedFile> {
    let Ok(root) = NormalizedPath::try_canonicalize(root) else {
        return Vec::new();
    };
    let mut paths = std::collections::BTreeSet::new();
    for file in files {
        let lines = if file.python {
            &file.python_commands
        } else {
            &file.lines
        };
        for line in lines {
            if !line.is_command || line.is_comment || !line.original.contains("--config") {
                continue;
            }
            if let Some(argv) = &line.argv {
                config_paths(argv.iter().map(String::as_str), &mut paths);
            } else {
                let tokens = shell_words(&line.original);
                for group in tokens
                    .split(|w| !w.quoted && matches!(w.value.as_str(), ";" | "|" | "&" | "(" | ")"))
                {
                    config_paths(group.iter().map(|w| w.value.as_str()), &mut paths);
                }
            }
        }
    }
    paths
        .into_iter()
        .filter_map(|path| {
            let path = NormalizedPath::try_canonicalize(root.join(path)).ok()?;
            let relative = path
                .strip_prefix(&root)
                .ok()?
                .as_path()
                .to_str()?
                .replace('\\', "/");
            if matches!(
                relative.as_str(),
                ".cargo/config.toml" | ".cargo/config" | ".config/nextest.toml"
            ) || !path.as_path().is_file()
            {
                return None;
            }
            let source = std::fs::read_to_string(path).ok()?;
            let mut file = super::scan::scan_text(relative, &source);
            file.config_source = Some(source);
            Some(file)
        })
        .collect()
}

fn config_paths<'a>(
    mut words: impl Iterator<Item = &'a str>,
    paths: &mut std::collections::BTreeSet<String>,
) {
    for word in words.by_ref() {
        match word.rsplit(['/', '\\']).next() {
            Some("echo" | "printf" | "git" | "grep" | "rg") => return,
            Some("soldr" | "cargo" | "soldr.exe" | "cargo.exe" | "$SOLDR" | "$CARGO") => break,
            _ => {}
        }
    }
    while let Some(arg) = words.next() {
        if arg == "--" {
            break;
        }
        let value = if arg == "--config" {
            words.next()
        } else {
            arg.strip_prefix("--config=")
        };
        if let Some(path) = value.filter(|p| !p.is_empty() && !p.contains(['=', '$'])) {
            paths.insert(path.to_owned());
        }
    }
}
