//! Runtime loading of CVB's editable LLM operating manual.
//!
//! The manual is deliberately kept outside the binary so updates to the
//! installed integration can be used without rebuilding CVB.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const CONTEXT_MAX_CHARS: usize = 20_000;
const MANUAL_FILE: &str = "manual.md";

pub(crate) fn assemble_context(manual: &str) -> Result<String, String> {
    assemble_context_with_limit(manual, CONTEXT_MAX_CHARS)
}

pub(crate) fn assemble_context_with_limit(manual: &str, limit: usize) -> Result<String, String> {
    let context = manual.to_string();
    let chars = context.chars().count();

    if chars > limit {
        return Err(format!(
            "CVB: initialization context is {chars} characters, exceeding the configured limit of {limit}"
        ));
    }

    Ok(context)
}

pub(crate) fn load_manual_text(bash_source: Option<&Path>) -> Result<String, String> {
    #[cfg(test)]
    if bash_source.is_none() {
        let test_manual = Path::new(env!("CARGO_MANIFEST_DIR")).join(MANUAL_FILE);
        if test_manual.is_file() {
            let contents = fs::read_to_string(&test_manual).map_err(|error| {
                format!(
                    "CVB: unable to read manual {}: {error}",
                    test_manual.display()
                )
            })?;
            if contents.is_empty() {
                return Err(format!("CVB: manual is empty: {}", test_manual.display()));
            }
            return Ok(contents);
        }
    }

    let path = match bash_source {
        Some(source) => locate_manual(source)?,
        None => {
            let env_source = env::var_os("CVB_BASH_SOURCE").map(PathBuf::from);
            match env_source {
                Some(ref s) => locate_manual(s)?,
                None => locate_manual(Path::new("."))?,
            }
        }
    };

    let contents = fs::read_to_string(&path)
        .map_err(|error| format!("CVB: unable to read manual {}: {error}", path.display()))?;

    if contents.is_empty() {
        return Err(format!("CVB: manual is empty: {}", path.display()));
    }

    Ok(contents)
}

/// The single source of truth for launch context and `cvb context`.
pub(crate) fn get_context_initialization() -> Result<String, String> {
    let manual = load_manual_text(None)?;
    assemble_context(&manual)
}

/// Finds `manual.md` next to the loaded `cvb.bash` (installed layout), falling
/// back to the directory above it (development layout, `data/cvb.bash`).
fn locate_manual(bash_source: &Path) -> Result<PathBuf, String> {
    let dir = match bash_source.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };

    let beside = dir.join(MANUAL_FILE);
    if beside.is_file() {
        return Ok(beside);
    }

    let above = dir.join("..").join(MANUAL_FILE);
    if above.is_file() {
        return Ok(above);
    }

    Err(format!(
        "CVB: manual not found: {} (also looked in {})",
        beside.display(),
        above.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);

            let path = env::temp_dir().join(format!(
                "cvb-context-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Installed layout: cvb.bash and manual.md in one directory.
    fn installed_layout(root: &Path, manual: &str) -> PathBuf {
        fs::write(root.join(MANUAL_FILE), manual).unwrap();
        let bash = root.join("cvb.bash");
        fs::write(&bash, "# wrapper\n").unwrap();
        bash
    }

    /// Development layout: data/cvb.bash with manual.md one level up.
    fn development_layout(root: &Path, manual: &str) -> PathBuf {
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join(MANUAL_FILE), manual).unwrap();
        let bash = root.join("data").join("cvb.bash");
        fs::write(&bash, "# wrapper\n").unwrap();
        bash
    }

    #[test]
    fn locates_manual_beside_the_wrapper() {
        let dir = TempDir::new("beside");
        let bash = installed_layout(dir.path(), "manual");

        assert_eq!(locate_manual(&bash).unwrap(), dir.path().join(MANUAL_FILE));
    }

    #[test]
    fn falls_back_to_the_directory_above_the_wrapper() {
        let dir = TempDir::new("above");
        let bash = development_layout(dir.path(), "manual");

        let found = locate_manual(&bash).unwrap();

        assert_eq!(fs::read_to_string(found).unwrap(), "manual");
    }

    #[test]
    fn manual_beside_the_wrapper_wins_over_the_one_above() {
        let dir = TempDir::new("prefer");
        let bash = development_layout(dir.path(), "above");
        fs::write(dir.path().join("data").join(MANUAL_FILE), "beside").unwrap();

        let found = locate_manual(&bash).unwrap();

        assert_eq!(fs::read_to_string(found).unwrap(), "beside");
    }

    #[test]
    fn missing_manual_is_a_clear_error() {
        let dir = TempDir::new("missing");
        let bash = dir.path().join("cvb.bash");
        fs::write(&bash, "# wrapper\n").unwrap();

        let error = load_manual_text(Some(&bash)).unwrap_err();

        assert!(error.contains("manual not found"), "{error}");
    }

    #[test]
    fn empty_manual_is_an_error() {
        let dir = TempDir::new("empty");
        let bash = installed_layout(dir.path(), "");

        let error = load_manual_text(Some(&bash)).unwrap_err();

        assert!(error.contains("empty"), "{error}");
    }

    #[test]
    fn manual_text_is_returned_unchanged() {
        let dir = TempDir::new("exact");
        let bash = installed_layout(dir.path(), "# Manual\n\nüñí\n");

        assert_eq!(
            load_manual_text(Some(&bash)).unwrap(),
            "# Manual\n\nüñí\n"
        );
    }

    #[test]
    fn manual_text_is_unchanged() {
        let manual = "MANUAL_SENTINEL {TOKEN} END";
        let context = assemble_context(manual).expect("build launch context");

        assert_eq!(context, manual);
    }

    #[test]
    fn manual_text_respects_exact_character_limit() {
        let manual = "MANUAL_SENTINEL";
        let exact_limit = manual.chars().count();

        assert!(
            assemble_context_with_limit(manual, exact_limit).is_ok(),
            "context should fit when the limit equals its character count"
        );

        let error = assemble_context_with_limit(manual, exact_limit - 1)
            .expect_err("context should exceed a limit one character too small");
        assert!(
            error.contains(&format!("configured limit of {}", exact_limit - 1)),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn the_manual_in_the_repository_fits_the_size_limit() {
        let manual_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(MANUAL_FILE);
        let manual = fs::read_to_string(&manual_path).expect("read manual.md");
        let context = assemble_context(&manual).expect("assemble context within budget");

        assert!(
            context.chars().count() <= CONTEXT_MAX_CHARS,
            "Context initialization exceeds 20,000 chars: {} chars",
            context.chars().count()
        );
    }

    #[test]
    fn manual_is_read_at_run_time_not_embedded() {
        let dir = TempDir::new("runtime");
        let bash = installed_layout(dir.path(), "first edition");

        assert_eq!(load_manual_text(Some(&bash)).unwrap(), "first edition");
        fs::write(dir.path().join(MANUAL_FILE), "second edition").unwrap();
        assert_eq!(load_manual_text(Some(&bash)).unwrap(), "second edition");
    }

    #[test]
    fn bash_wrapper_no_longer_initializes_context() {
        let wrapper = include_str!("../data/cvb.bash");

        assert!(
            !wrapper.contains("manual"),
            "wrapper still references the manual"
        );

        for line in wrapper.lines().filter(|line| line.contains("command cvb")) {
            let command = line.trim().strip_prefix("if ").unwrap_or(line.trim());
            let command = command.strip_suffix("; then").unwrap_or(command);
            assert!(
                command.ends_with("command cvb \"$@\""),
                "wrapper must only forward the user's own arguments: {line}"
            );
        }
    }

    #[test]
    fn context_text_equals_launch_text_byte_for_byte() {
        let manual_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(MANUAL_FILE);
        let manual = fs::read_to_string(&manual_path).expect("read manual.md");
        let launch_text = assemble_context(&manual).unwrap();
        let context_cmd_text = get_context_initialization().unwrap();
        assert_eq!(launch_text, context_cmd_text);
    }
}
