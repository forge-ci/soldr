//! Cargo argument inspection shared by dispatch and remote attestations.

/// Return the first positional argument (skipping flags) of the cargo
/// front-door args, which is conventionally the cargo subcommand.
pub fn first_cargo_subcommand(args: &[String]) -> Option<&str> {
    first_cargo_subcommand_index(args).map(|idx| args[idx].as_str())
}

pub fn first_cargo_subcommand_index(args: &[String]) -> Option<usize> {
    let mut skip_next = false;
    for (idx, arg) in args.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--" {
            break;
        }
        if arg.starts_with('+') && arg.len() > 1 {
            continue;
        }
        if cargo_global_arg_takes_value(arg) {
            skip_next = !arg.contains('=');
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        return Some(idx);
    }
    None
}

pub fn cargo_global_arg_takes_value(arg: &str) -> bool {
    matches!(
        arg,
        "-C" | "-Z"
            | "-j"
            | "--color"
            | "--config"
            | "--jobs"
            | "--manifest-path"
            | "--message-format"
            | "--target-dir"
    ) || arg.starts_with("-C=")
        || arg.starts_with("-Z=")
        || arg.starts_with("-j=")
        || arg.starts_with("--color=")
        || arg.starts_with("--config=")
        || arg.starts_with("--jobs=")
        || arg.starts_with("--manifest-path=")
        || arg.starts_with("--message-format=")
        || arg.starts_with("--target-dir=")
}

/// Extract the `--target <value>` (either spelling) argument from a cargo
/// invocation's argv, if present.
pub fn target_arg_value(args: &[String]) -> Option<String> {
    let mut index = 0;
    while index < args.len() {
        if let Some(value) = args[index].strip_prefix("--target=") {
            return Some(value.to_string());
        }
        if args[index] == "--target" {
            return args.get(index + 1).cloned();
        }
        index += 1;
    }
    None
}

/// Target options in argv order, excluding arguments forwarded after `--`.
pub fn cargo_target_options(
    args: &[String],
) -> impl Iterator<Item = (std::ops::Range<usize>, &str)> {
    let mut args = args
        .iter()
        .enumerate()
        .take_while(|(_, arg)| *arg != "--")
        .peekable();
    std::iter::from_fn(move || {
        while let Some((index, arg)) = args.next() {
            if let Some(value) = arg
                .strip_prefix("--target=")
                .filter(|value| !value.is_empty())
            {
                return Some((index..index + 1, value));
            }
            if arg == "--target"
                && args
                    .peek()
                    .is_some_and(|(_, value)| !value.is_empty() && !value.starts_with('-'))
            {
                let (_, value) = args.next().expect("peeked target value");
                return Some((index..index + 2, value.as_str()));
            }
        }
        None
    })
}

pub fn cargo_args_targets(args: &[String]) -> impl Iterator<Item = &str> {
    cargo_target_options(args).map(|(_, target)| target)
}

pub fn cargo_target_triple(args: &[String], host: &str) -> String {
    let mut targets = cargo_args_targets(args);
    match (targets.next(), targets.next()) {
        (Some(target), None) => target.to_owned(),
        (None, _) => crate::core::EnvKey::CargoBuildTarget
            .var()
            .unwrap_or_else(|_| host.to_owned()),
        // Completion telemetry has a single-target field. Leave it unset
        // for batches instead of attributing the work to the host.
        (Some(_), Some(_)) => String::new(),
    }
}
