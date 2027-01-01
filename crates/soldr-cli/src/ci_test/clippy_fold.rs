//! Clippy inside the Dylint analysis stage of `soldr ci-test` (soldr#6015).
//!
//! The same option and the same rule as `soldr lint`: see
//! [`crate::clippy_in_dylint`]. The combined stage keeps the name
//! `dylint-workspace`, and the plan has no `clippy` stage.

use super::model::{CiStageId, CompilerExecutionGroup, Stage, SubsumedStep};
use crate::clippy_in_dylint::{fold_argv, strip_flag, ClippyPass};

const COMBINED_STAGE: &str = "dylint-workspace";

fn position(stages: &[Stage], id: CiStageId) -> Option<usize> {
    stages
        .iter()
        .position(|stage| CiStageId::from_stage_name(&stage.name) == id)
}

/// Whether these stages run Clippy inside the Dylint analysis. Read from the
/// command, so a plan that merely lost its `clippy` stage is not mistaken for
/// a combined one.
pub(super) fn clippy_pass_of(stages: &[Stage]) -> ClippyPass {
    let combined = position(stages, CiStageId::DylintWorkspace)
        .and_then(|index| stages[index].command.get(2..))
        .and_then(|args| strip_flag(args).ok())
        .is_some_and(|(_, scope)| scope.is_some());
    if combined {
        ClippyPass::InDylint
    } else {
        ClippyPass::Separate
    }
}

/// Both `soldr cargo ...` commands as one, or `None` when they check different
/// things. The frozen Dylint library selection stays as it is.
fn fold_commands(clippy: &[String], dylint: &[String]) -> Option<Vec<String>> {
    let (front_door, clippy) = clippy.split_at_checked(2)?;
    let dylint = dylint.strip_prefix(front_door)?;
    let separator = dylint.iter().position(|arg| arg == "--")?;
    let (library, cargo) = (dylint.get(1..separator)?, &dylint[separator..]);
    let every_library = ["dylint".to_owned(), "--all".to_owned()];
    let mut shared = fold_argv(clippy, &[every_library.as_slice(), cargo].concat())?;
    let all = shared.iter().position(|arg| arg == "--all")?;
    shared.splice(all..=all, library.iter().cloned());
    Some([front_door, shared.as_slice()].concat())
}

/// Join the `clippy` and `dylint-workspace` stages when one compile can serve
/// both, and move every edge that pointed at `clippy`.
pub(super) fn fold_clippy_stage(
    stages: &mut Vec<Stage>,
    groups: &mut Vec<CompilerExecutionGroup>,
    subsumed: &mut [SubsumedStep],
) {
    let (Some(clippy), Some(dylint)) = (
        position(stages, CiStageId::Clippy),
        position(stages, CiStageId::DylintWorkspace),
    ) else {
        return;
    };
    let Some(command) = fold_commands(&stages[clippy].command, &stages[dylint].command) else {
        return;
    };
    stages[dylint].command = command;
    let clippy = stages.remove(clippy);
    for stage in stages.iter_mut() {
        let Some(edge) = stage
            .depends_on
            .iter()
            .position(|name| *name == clippy.name)
        else {
            continue;
        };
        let builds_the_library = matches!(
            CiStageId::from_stage_name(&stage.name),
            CiStageId::DylintLibrary | CiStageId::DylintCook
        );
        let moved = if builds_the_library {
            // The combined stage needs the lint library, so the library can
            // only wait for what Clippy itself waited for.
            clippy.depends_on.clone()
        } else {
            // Everything else waited for a clean Clippy, and still does.
            vec![COMBINED_STAGE.to_owned()]
        };
        stage.depends_on.splice(edge..=edge, moved);
    }
    groups.retain(|group| !group.stages.contains(&clippy.name));
    for step in subsumed {
        if step.subsumed_by == clippy.name {
            step.subsumed_by = COMBINED_STAGE;
        }
    }
}

#[cfg(test)]
#[path = "clippy_fold_tests.rs"]
mod tests;
