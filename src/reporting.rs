use declare_clippy_lint::LintInfo;
use rustc_ast::visit::{Visitor, walk_attribute, walk_crate};
use rustc_ast::{Attribute, Crate, MetaItemInner};
use rustc_hir::hir_id::CRATE_HIR_ID;
use rustc_lint::Level;
use rustc_middle::ty::TyCtxt;
use rustc_session::Session;
use rustc_span::def_id::LOCAL_CRATE;
use rustc_span::symbol::sym;
use rustc_span::{FileName, SourceFile, Span};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::{fs, io};

pub const REPORT_ARG: &str = "--clippy-report";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GlobalLintLevel {
    origin: &'static str,
    level: &'static str,
    lint: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SourceException {
    file: PathBuf,
    line: usize,
    kind: &'static str,
    lint: String,
}

#[derive(Clone, Debug, Default)]
struct FileSummary {
    lines: usize,
    source_exceptions: usize,
}

pub struct ClippyReport {
    output_path: PathBuf,
    evaluated_lints: BTreeSet<String>,
    source_exceptions: BTreeSet<SourceException>,
    global_lint_levels: BTreeSet<GlobalLintLevel>,
    files: BTreeMap<PathBuf, FileSummary>,
}

impl ClippyReport {
    pub fn new(output_path: PathBuf, global_lint_levels: BTreeSet<GlobalLintLevel>) -> Self {
        Self {
            output_path,
            evaluated_lints: BTreeSet::new(),
            source_exceptions: BTreeSet::new(),
            global_lint_levels,
            files: BTreeMap::new(),
        }
    }

    pub fn collect_source_exceptions(&mut self, sess: &Session, krate: &Crate) -> io::Result<()> {
        let mut collector = SourceExceptionCollector {
            sess,
            source_exceptions: BTreeSet::new(),
        };
        walk_crate(&mut collector, krate);
        self.source_exceptions.extend(collector.source_exceptions);
        Ok(())
    }

    pub fn finish_analysis(&mut self, tcx: TyCtxt<'_>, declared_lints: &[&LintInfo]) -> io::Result<()> {
        self.collect_evaluated_lints(tcx, declared_lints);
        self.collect_files(tcx.sess);
        self.apply_source_exception_counts();
        Ok(())
    }

    pub fn write(self) -> io::Result<()> {
        if let Some(parent) = self.output_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let file_name = self
            .output_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("clippy-report.md");
        let tmp_path = self.output_path.with_file_name(format!("{file_name}.tmp"));
        fs::write(&tmp_path, self.render_markdown())?;
        fs::rename(tmp_path, self.output_path)?;
        Ok(())
    }

    fn collect_evaluated_lints(&mut self, tcx: TyCtxt<'_>, declared_lints: &[&LintInfo]) {
        self.evaluated_lints.extend(
            declared_lints
                .iter()
                .filter(|info| tcx.lint_level_at_node(info.lint, CRATE_HIR_ID).level != Level::Allow)
                .map(|info| info.lint.name.to_string()),
        );
    }

    fn collect_files(&mut self, sess: &Session) {
        let source_map = sess.source_map();
        for source_file in source_map.files().iter() {
            let Some(path) = normalize_source_file_path(sess, source_file) else {
                continue;
            };

            self.files.entry(path).or_insert_with(|| FileSummary {
                lines: source_file.lines().len(),
                source_exceptions: 0,
            });
        }
    }

    fn apply_source_exception_counts(&mut self) {
        for exception in &self.source_exceptions {
            self.files.entry(exception.file.clone()).or_default().source_exceptions += 1;
        }
    }

    fn render_markdown(&self) -> String {
        let mut output = String::from("# Clippy report\n\n");

        output.push_str("## Evaluated lints\n\n");
        output.push_str("| lint |\n| --- |\n");
        for lint in &self.evaluated_lints {
            let _ = writeln!(output, "| `{lint}` |");
        }

        output.push_str("\n## Source-level inline exceptions\n\n");
        if self.source_exceptions.is_empty() {
            output.push_str("_None._\n");
        } else {
            output.push_str("| file | line | kind | lint |\n| --- | ---: | --- | --- |\n");
            for exception in &self.source_exceptions {
                let _ = writeln!(
                    output,
                    "| `{}` | {} | `{}` | `{}` |",
                    exception.file.display(),
                    exception.line,
                    exception.kind,
                    exception.lint,
                );
            }
        }

        output.push_str("\n## Command-line and global lint-level settings\n\n");
        if self.global_lint_levels.is_empty() {
            output.push_str("_None._\n");
        } else {
            output.push_str("| origin | level | lint |\n| --- | --- | --- |\n");
            for level in &self.global_lint_levels {
                let _ = writeln!(output, "| {} | `{}` | `{}` |", level.origin, level.level, level.lint);
            }
        }

        output.push_str("\n## Files processed\n\n");
        output.push_str("| file | lines | source exceptions |\n| --- | ---: | ---: |\n");
        for (file, summary) in &self.files {
            let _ = writeln!(
                output,
                "| `{}` | {} | {} |",
                file.display(),
                summary.lines,
                summary.source_exceptions,
            );
        }

        output
    }
}

struct SourceExceptionCollector<'a> {
    sess: &'a Session,
    source_exceptions: BTreeSet<SourceException>,
}

impl Visitor<'_> for SourceExceptionCollector<'_> {
    fn visit_attribute(&mut self, attr: &Attribute) {
        let Some(name) = attr.name() else {
            return;
        };
        let kind = match name {
            sym::allow => "allow",
            sym::expect => "expect",
            _ => {
                walk_attribute(self, attr);
                return;
            },
        };

        if let Some(items) = attr.meta_item_list()
            && let Some((file, line)) = source_location(self.sess, attr.span)
        {
            for item in items {
                if let Some(lint) = clippy_lint_name(&item) {
                    self.source_exceptions.insert(SourceException {
                        file: file.clone(),
                        line,
                        kind,
                        lint,
                    });
                }
            }
        }

        walk_attribute(self, attr);
    }
}

pub fn global_lint_levels_from_args(args: &[String], origin: &'static str) -> BTreeSet<GlobalLintLevel> {
    let mut levels = BTreeSet::new();
    let mut index = 0;

    while index < args.len() {
        let arg = args[index].as_str();
        if let Some((level, lint, consumes_next)) = parse_lint_level_arg(arg, args.get(index + 1).map(String::as_str))
            && lint.starts_with("clippy::")
        {
            levels.insert(GlobalLintLevel {
                origin,
                level,
                lint: lint.to_string(),
            });
            if consumes_next {
                index += 1;
            }
        }

        index += 1;
    }

    levels
}

fn parse_lint_level_arg<'a>(arg: &'a str, next: Option<&'a str>) -> Option<(&'static str, &'a str, bool)> {
    for (flag, level) in [
        ("--allow", "allow"),
        ("--warn", "warn"),
        ("--deny", "deny"),
        ("--forbid", "forbid"),
        ("--force-warn", "force-warn"),
    ] {
        if arg == flag {
            return next.map(|lint| (level, lint, true));
        }
        if let Some(lint) = arg.strip_prefix(flag).and_then(|value| value.strip_prefix('=')) {
            return Some((level, lint, false));
        }
    }

    for (flag, level) in [("-A", "allow"), ("-W", "warn"), ("-D", "deny"), ("-F", "forbid")] {
        if arg == flag {
            return next.map(|lint| (level, lint, true));
        }
        if let Some(lint) = arg.strip_prefix(flag)
            && !lint.is_empty()
        {
            return Some((level, lint, false));
        }
    }

    None
}

fn clippy_lint_name(item: &MetaItemInner) -> Option<String> {
    let path = item.meta_item()?.path.segments.as_slice();
    let [tool, lint] = path else {
        return None;
    };
    if tool.ident.name != sym::clippy {
        return None;
    }

    Some(format!("clippy::{}", lint.ident.name))
}

fn source_location(sess: &Session, span: Span) -> Option<(PathBuf, usize)> {
    let source_file_and_line = sess.source_map().lookup_line(span.lo()).ok()?;
    let path = normalize_source_file_path(sess, &source_file_and_line.sf)?;
    Some((path, source_file_and_line.line + 1))
}

fn normalize_source_file_path(sess: &Session, source_file: &SourceFile) -> Option<PathBuf> {
    let FileName::Real(path_name) = &source_file.name else {
        return None;
    };
    if source_file.cnum != LOCAL_CRATE {
        return None;
    }
    let mut path = path_name.local_path()?.to_path_buf();
    if !path.is_relative()
        && let Some(working_dir) = sess.source_map().working_dir().local_path()
        && let Ok(stripped) = path.strip_prefix(working_dir)
    {
        path = stripped.to_path_buf();
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::{ClippyReport, GlobalLintLevel, global_lint_levels_from_args, parse_lint_level_arg};
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    #[test]
    fn parse_lint_level_arg_handles_short_and_long_forms() {
        assert_eq!(
            parse_lint_level_arg("-Aclippy::all", None),
            Some(("allow", "clippy::all", false))
        );
        assert_eq!(
            parse_lint_level_arg("--force-warn=clippy::pedantic", None),
            Some(("force-warn", "clippy::pedantic", false))
        );
        assert_eq!(
            parse_lint_level_arg("--deny", Some("clippy::restriction")),
            Some(("deny", "clippy::restriction", true))
        );
    }

    #[test]
    fn global_lint_levels_filter_to_clippy() {
        let args = vec![
            "--allow".to_string(),
            "clippy::style".to_string(),
            "-Dwarnings".to_string(),
            "-Wclippy::pedantic".to_string(),
        ];
        let levels = global_lint_levels_from_args(&args, "rustc arguments");
        assert_eq!(
            levels,
            BTreeSet::from([
                GlobalLintLevel {
                    origin: "rustc arguments",
                    level: "allow",
                    lint: "clippy::style".into(),
                },
                GlobalLintLevel {
                    origin: "rustc arguments",
                    level: "warn",
                    lint: "clippy::pedantic".into(),
                },
            ])
        );
    }

    #[test]
    fn markdown_render_contains_all_sections() {
        let report = ClippyReport::new(
            PathBuf::from("report.md"),
            BTreeSet::from([GlobalLintLevel {
                origin: "rustc arguments",
                level: "allow",
                lint: "clippy::style".into(),
            }]),
        );
        let rendered = report.render_markdown();
        assert!(rendered.contains("## Evaluated lints"));
        assert!(rendered.contains("## Source-level inline exceptions"));
        assert!(rendered.contains("## Command-line and global lint-level settings"));
        assert!(rendered.contains("## Files processed"));
    }
}
