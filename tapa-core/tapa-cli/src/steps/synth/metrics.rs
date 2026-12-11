//! Effective synthesis metrics — instantiated children and recursive area
//! totals — backing the synth report emitter (`report.rs`).

use tapa_ir::{Area, Design, Task, TaskLevel};

use crate::error::{CliError, Result};

/// The children `task` actually instantiates, as `(name, count, definition)`.
///
/// A child named with no instances, or one the design does not define,
/// contributes nothing and is skipped rather than reported as absent — the
/// design may legitimately reference an externally supplied module.
pub(super) fn instantiated_children<'a>(
    design: &'a Design,
    task: &'a Task,
) -> impl Iterator<Item = (&'a str, usize, &'a Task)> {
    task.tasks.iter().filter_map(|(name, instances)| {
        if task.level != TaskLevel::Upper || instances.is_empty() {
            return None;
        }
        Some((name.as_str(), instances.len(), design.tasks.get(name)?))
    })
}

/// Return a task's effective total area.
///
/// A stored `total_area` is an explicit post-synthesis override. Without one,
/// derive the total from the task's HLS `self_area` and every instantiated
/// child. A task with neither is unannotated, and reports say so rather than
/// counting it as free.
pub(super) fn effective_total_area(
    task_name: &str,
    task: &Task,
    children: impl Iterator<Item = (usize, Option<Area>)>,
) -> Result<Option<Area>> {
    if let Some(total) = task.total_area {
        return Ok(Some(total));
    }
    let Some(mut total) = task.self_area else {
        return Ok(None);
    };

    for (count, area) in children {
        let Some(child_total) = area else {
            continue;
        };
        let count = u64::try_from(count).map_err(|error| {
            CliError::Report(format!(
                "task `{task_name}` has too many child instances: {error}"
            ))
        })?;
        total = total
            .checked_add_scaled(child_total, count)
            .ok_or_else(|| {
                CliError::Report(format!(
                    "area overflows while aggregating task `{task_name}`"
                ))
            })?;
    }
    Ok(Some(total))
}
