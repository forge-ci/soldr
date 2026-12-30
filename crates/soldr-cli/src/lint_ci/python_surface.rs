//! Python-aware view of helper scripts (soldr#5159): a bare string statement
//! (a docstring) is prose, and the string or argv handed to a process call is
//! a command.

/// Calls whose first argument is a command.
const PROCESS_CALLS: &[&str] = &[
    "run",
    "Popen",
    "call",
    "check_call",
    "check_output",
    "system",
    "popen",
    "getoutput",
    "getstatusoutput",
    "create_subprocess_shell",
    "create_subprocess_exec",
];

/// Heads that make an argv list a command even when it is not passed to a
/// call directly (`cmd = ["cargo", ...]`).
const ARGV_HEADS: &[&str] = &[
    "soldr",
    "cargo",
    "cargo-xwin",
    "cargo-zigbuild",
    "zig",
    "clang",
    "clang++",
    "clang-cl",
    "gcc",
    "g++",
    "cc",
    "c++",
];

/// Heads whose whitespace-carrying arguments are themselves shell text.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "cmd", "pwsh", "powershell"];

/// Stands in for an argument that is not a literal word.
const OPAQUE: &str = "$ARG";

#[derive(Debug, PartialEq, Eq)]
enum Kind {
    Str(String),
    Name(String),
    Punct(char),
    /// End of a logical line (never emitted inside brackets).
    Newline,
}

#[derive(Debug)]
struct Token {
    kind: Kind,
    line: u32,
    start: usize,
    end: usize,
}

pub(super) fn is_python(rel_path: &str, text: &str) -> bool {
    rel_path.ends_with(".py")
        || text.lines().next().is_some_and(|first| {
            first.starts_with("#!") && (first.contains("python") || first.contains("uv run"))
        })
}

fn lex(chars: &[char]) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    let (mut at, mut line, mut depth) = (0, 1u32, 0u32);
    while at < chars.len() {
        let (start, start_line, c) = (at, line, chars[at]);
        let kind = if c == '#' {
            while at < chars.len() && chars[at] != '\n' {
                at += 1;
            }
            continue;
        } else if c == '\n' {
            at += 1;
            line += 1;
            if depth > 0 {
                continue;
            }
            Kind::Newline
        } else if c == '\\' && chars.get(at + 1) == Some(&'\n') {
            at += 2;
            line += 1;
            continue;
        } else if c.is_whitespace() {
            at += 1;
            continue;
        } else if c == '"' || c == '\'' {
            Kind::Str(lex_string(chars, &mut at, &mut line))
        } else if c.is_alphanumeric() || c == '_' {
            while at < chars.len() && (chars[at].is_alphanumeric() || chars[at] == '_') {
                at += 1;
            }
            let word: String = chars[start..at].iter().collect();
            let prefix = word.len() <= 2 && word.chars().all(|c| "rRbBuUfF".contains(c));
            if prefix && matches!(chars.get(at), Some('"' | '\'')) {
                let value = lex_string(chars, &mut at, &mut line);
                Kind::Str(value)
            } else {
                Kind::Name(word)
            }
        } else {
            at += 1;
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            Kind::Punct(c)
        };
        tokens.push(Token {
            kind,
            line: start_line,
            start,
            end: at,
        });
    }
    tokens
}

/// Consume the literal whose opening quote is at `*at`. Escapes other than
/// `\n`, the quote and the backslash are kept as written.
fn lex_string(chars: &[char], at: &mut usize, line: &mut u32) -> String {
    let quote = chars[*at];
    let triple = chars.get(*at + 1) == Some(&quote) && chars.get(*at + 2) == Some(&quote);
    let width = if triple { 3 } else { 1 };
    *at += width;
    let mut value = String::new();
    while *at < chars.len() {
        let c = chars[*at];
        if c == quote
            && (!triple
                || (chars.get(*at + 1) == Some(&quote) && chars.get(*at + 2) == Some(&quote)))
        {
            *at += width;
            return value;
        }
        if c == '\\' {
            if let Some(&next) = chars.get(*at + 1) {
                *at += 2;
                if next == '\n' {
                    *line += 1;
                } else if next == 'n' {
                    value.push('\n');
                } else {
                    if next != quote && next != '\\' {
                        value.push('\\');
                    }
                    value.push(next);
                }
                continue;
            }
        }
        if c == '\n' {
            if !triple {
                return value;
            }
            *line += 1;
        }
        value.push(c);
        *at += 1;
    }
    value
}

/// `text` with every bare string statement blanked; line numbers are kept.
pub(super) fn blank_docstrings(text: &str) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    let tokens = lex(&chars);
    let mut index = 0;
    let mut statement_start = true;
    while index < tokens.len() {
        if statement_start {
            let mut end = index;
            while matches!(tokens.get(end), Some(t) if matches!(t.kind, Kind::Str(_))) {
                end += 1;
            }
            if end > index && matches!(tokens.get(end).map(|t| &t.kind), None | Some(Kind::Newline))
            {
                for token in &tokens[index..end] {
                    for c in &mut chars[token.start..token.end] {
                        if *c != '\n' {
                            *c = ' ';
                        }
                    }
                }
                index = end;
            }
        }
        statement_start = tokens.get(index).is_some_and(|t| t.kind == Kind::Newline);
        index += 1;
    }
    chars.into_iter().collect()
}

/// Commands handed to process calls and literal argv lists, as
/// `(1-based line, shell text)`.
pub(super) struct Invocation {
    pub line: u32,
    pub text: String,
    pub argv: Option<Vec<String>>,
}

pub(super) fn commands(text: &str, writes: &mut Vec<EnvWrite>) -> Vec<Invocation> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = lex(&chars);
    environment_writes(&tokens, writes);
    tokens.retain(|t| t.kind != Kind::Newline);
    let punct =
        |index: usize, c: char| matches!(tokens.get(index), Some(t) if t.kind == Kind::Punct(c));
    let mut out = Vec::new();
    let mut taken = std::collections::BTreeSet::new();
    for (index, token) in tokens.iter().enumerate() {
        let Kind::Name(name) = &token.kind else {
            continue;
        };
        if !PROCESS_CALLS.contains(&name.as_str()) || !punct(index + 1, '(') {
            continue;
        }
        let mut first = index + 2;
        if matches!(tokens.get(first), Some(t) if matches!(t.kind, Kind::Name(_)))
            && punct(first + 1, '=')
        {
            first += 2;
        }
        match tokens.get(first) {
            Some(t) if name == "create_subprocess_exec" => {
                let argv = elements(&tokens, index + 2);
                push_argv(&mut out, t.line, &argv);
            }
            Some(Token {
                kind: Kind::Str(value),
                line,
                ..
            }) => push_shell(&mut out, *line, value),
            Some(t) if punct(first, '[') || punct(first, '(') => {
                taken.insert(first);
                push_argv(&mut out, t.line, &elements(&tokens, first + 1));
            }
            _ => {}
        }
    }
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != Kind::Punct('[') || taken.contains(&index) {
            continue;
        }
        let argv = elements(&tokens, index + 1);
        let Some(Some(head)) = argv.first() else {
            continue;
        };
        let strong = matches!(head.as_str(), "soldr" | "cargo" | "zig")
            || argv.iter().flatten().any(|arg| arg.starts_with('-'));
        if ARGV_HEADS.contains(&head.as_str()) && strong {
            push_argv(&mut out, token.line, &argv);
        }
    }
    out
}

/// The comma-separated elements starting at `from`, up to the closing bracket.
/// `None` marks an element that is not a plain literal.
fn elements(tokens: &[Token], from: usize) -> Vec<Option<String>> {
    let mut out = Vec::new();
    let mut current: Option<Option<String>> = None;
    let mut depth = 0u32;
    for token in tokens.iter().skip(from) {
        match &token.kind {
            // Top-level keyword arguments configure the Python process
            // (cwd, env, etc.). They never add a positional test filter.
            Kind::Punct('=') if depth == 0 => {
                current = None;
                break;
            }
            Kind::Punct(')' | ']' | '}') if depth == 0 => break,
            Kind::Punct(',') if depth == 0 => {
                out.extend(current.take());
                continue;
            }
            Kind::Punct('(' | '[' | '{') => depth += 1,
            Kind::Punct(')' | ']' | '}') => depth -= 1,
            Kind::Punct(_) | Kind::Name(_) | Kind::Str(_) | Kind::Newline => {}
        }
        current = Some(match (&current, &token.kind) {
            (None, Kind::Str(value)) => Some(value.clone()),
            _ => None,
        });
    }
    out.extend(current);
    out
}

fn push_argv(out: &mut Vec<Invocation>, line: u32, argv: &[Option<String>]) {
    let shell = argv
        .first()
        .and_then(Option::as_deref)
        .is_some_and(|head| SHELLS.contains(&head.rsplit(['/', '\\']).next().unwrap_or(head)));
    let words: Vec<&str> = argv
        .iter()
        .map(|arg| match arg.as_deref() {
            Some(arg) if shell || !arg.contains(char::is_whitespace) => arg,
            _ => OPAQUE,
        })
        .collect();
    // Cross-target checks consume the legacy command display. Policy checks
    // consume the original elements: a quoted TOML value is one argument.
    out.push(Invocation {
        line,
        text: words.join(" "),
        argv: Some(
            argv.iter()
                .map(|a| a.as_deref().unwrap_or(OPAQUE).to_owned())
                .collect(),
        ),
    });
}

fn push_shell(out: &mut Vec<Invocation>, line: u32, text: &str) {
    for (offset, command) in (0u32..).zip(text.lines()) {
        if !command.trim().is_empty() {
            out.push(Invocation {
                line: line + offset,
                text: command.to_owned(),
                argv: None,
            });
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct EnvWrite {
    pub line: u32,
    pub key: String,
    pub value: String,
}

/// Use token boundaries so reads, comparisons, comments and quoted examples
/// cannot masquerade as writes. Preserve computed widths as opaque values.
// Follow environment bindings (including annotated assignments and names
// passed to a child with env=). An arbitrary mapping is not an environment.
fn environment_names(tokens: &[Token]) -> std::collections::BTreeSet<&str> {
    let mut bindings = std::collections::BTreeSet::new();
    let mut calls = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        match &token.kind {
            Kind::Punct('(' | '[' | '{') => {
                let child = token.kind == Kind::Punct('(')
                    && i > 0
                    && matches!(&tokens[i-1].kind, Kind::Name(n) if n=="child_env");
                calls.push(child);
                if child {
                    if let Some(Token {
                        kind: Kind::Name(value),
                        ..
                    }) = tokens.get(i + 1)
                    {
                        if !matches!(tokens.get(i + 2).map(|t| &t.kind), Some(Kind::Punct('='))) {
                            bindings.insert(value.as_str());
                        }
                    }
                }
            }
            Kind::Punct(')' | ']' | '}') => {
                calls.pop();
            }
            Kind::Name(key)
                if key == "env"
                    || (matches!(key.as_str(), "values" | "base")
                        && calls.last() == Some(&true)) =>
            {
                if let [Token {
                    kind: Kind::Punct('='),
                    ..
                }, Token {
                    kind: Kind::Name(value),
                    ..
                }, ..] = &tokens[i + 1..]
                {
                    if value != "dict" {
                        bindings.insert(value.as_str());
                    }
                }
            }
            Kind::Name(_) | Kind::Str(_) | Kind::Punct(_) | Kind::Newline => {}
        }
    }
    bindings
}

fn environment_context(tokens: &[Token], bindings: &std::collections::BTreeSet<&str>) -> bool {
    let name = |t: &Token| matches!(&t.kind,Kind::Name(s) if matches!(s.as_str(),"env"|"environment"|"environ") || s.ends_with("_env") || bindings.contains(s.as_str()));
    let start = tokens
        .iter()
        .rposition(|t| matches!(t.kind, Kind::Newline | Kind::Punct(';')))
        .map_or(0, |i| i + 1);
    let stmt = &tokens[start..];
    if stmt
        .windows(2)
        .any(|w| name(&w[0]) && matches!(w[1].kind, Kind::Punct('=' | ':' | '[')))
    {
        return true;
    }
    if stmt.windows(3).any(|w| {
        name(&w[0])
            && w[1].kind == Kind::Punct('.')
            && matches!(&w[2].kind,Kind::Name(s) if matches!(s.as_str(),"update"|"setdefault"))
    }) {
        return true;
    }
    stmt.iter().any(|t|matches!(&t.kind,Kind::Name(s) if matches!(s.as_str(),"putenv"|"DockerEnvVar"|"set_key"|"child_env")))
}

fn environment_writes(tokens: &[Token], writes: &mut Vec<EnvWrite>) {
    let bindings = environment_names(tokens);
    let kind = |i: usize| tokens.get(i).map(|t| &t.kind);
    let name = |i: usize| match kind(i) {
        Some(Kind::Name(n)) => n.as_str(),
        _ => "",
    };
    for (i, token) in tokens.iter().enumerate() {
        let named_key = i >= 2 && name(i - 2) == "EnvKey";
        let key_start = if named_key { i - 2 } else { i };
        let key = match &token.kind {
            Kind::Str(k) | Kind::Name(k) if k.contains('_') => k,
            Kind::Str(_) | Kind::Name(_) | Kind::Punct(_) | Kind::Newline => continue,
        };
        let end = if named_key && name(i + 2) == "value" {
            i + 3
        } else {
            i + 1
        };
        let value_index = match kind(end) {
            Some(Kind::Punct(']')) if kind(end + 1) == Some(&Kind::Punct('=')) => end + 2,
            Some(Kind::Punct(':')) if named_key || matches!(token.kind, Kind::Str(_)) => end + 1,
            Some(Kind::Punct(','))
                if key_start >= 2
                    && matches!(
                        name(key_start - 2),
                        "setdefault" | "set_key" | "DockerEnvVar" | "putenv"
                    ) =>
            {
                end + 1
            }
            Some(Kind::Punct('='))
                if i > 0 && matches!(kind(i - 1), Some(Kind::Punct('(' | ','))) =>
            {
                end + 1
            }
            _ => continue,
        };
        if !environment_context(&tokens[..key_start], &bindings) {
            continue;
        }
        let value = match kind(value_index) {
            Some(Kind::Punct('=')) | None => continue,
            Some(Kind::Str(v) | Kind::Name(v)) => v.clone(),
            _ => OPAQUE.to_owned(),
        };
        writes.push(EnvWrite {
            line: token.line,
            key: key.clone(),
            value,
        });
    }
}
