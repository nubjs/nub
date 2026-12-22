//! Workspace detection, package.json parsing and script resolution. A
//! workspace's members, `--filter` and run order are the engine's
//! (`aube_workspace`).

pub mod detect;
pub mod env;
pub mod npmrc;
pub mod scripts;
pub mod shell_escape;

/// Resolve workspace concurrency per pnpm semantics.
/// Default: min(4, available_parallelism). ≤0: cores - abs(n). Positive: direct.
pub fn resolve_workspace_concurrency(opt: Option<i32>) -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    match opt {
        None => cores.clamp(1, 4),
        Some(n) if n <= 0 => cores.saturating_sub(n.unsigned_abs() as usize).max(1),
        Some(n) => n as usize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_concurrency_defaults() {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        assert_eq!(resolve_workspace_concurrency(None), cores.clamp(1, 4));
        assert_eq!(resolve_workspace_concurrency(Some(8)), 8);
        assert_eq!(resolve_workspace_concurrency(Some(0)), cores.max(1));
        assert_eq!(
            resolve_workspace_concurrency(Some(-1)),
            cores.saturating_sub(1).max(1)
        );
    }
}
