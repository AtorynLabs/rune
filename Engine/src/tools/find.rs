//! `find_files` — locate files by path pattern.
//!
//! A pattern with no `/` is matched at any depth, because that is what someone
//! means by `*.rs`. Anything with a `/` — relative or absolute — is matched
//! against the path as written, where `**` is the only wildcard that crosses
//! directories; the walk starts in the folders it names (`tools::Scope`).

use serde_json::{json, Value};

use super::{
    field_opt_str, field_opt_u64, field_str, flat_schema, plural, Outcome, Tool, ToolCtx, ToolDecl,
};
use crate::error::Result;
use crate::scan::walk::{self, Options};

pub struct FindFiles(pub std::sync::Arc<crate::limits::Limits>);

impl Tool for FindFiles {
    fn name(&self) -> &'static str {
        "find_files"
    }

    fn mutates(&self) -> bool {
        false
    }

    fn concurrent(&self) -> bool {
        true
    }

    fn declaration(&self) -> ToolDecl {
        ToolDecl {
            name: "find_files".into(),
            description:
                "Find files by path pattern. Supports wildcards (*, **, ?), character classes ([a-z]), alternatives (a|b), and brace expansions ({a,b}). Always scope large workspaces with a folder prefix when known (e.g. src/**/*.py) so the walk does not spend its entry budget in unrelated trees."
                    .into(),
            parameters: flat_schema(
                json!({
                    "pattern": {
                        "type": "string",
                        "description": "Glob pattern from the project directory (or an absolute/`~/` path), e.g. *.{ts,tsx}, {package.json,README.md}, src/**/*.py, or docs/{api,guide}/*.md. Bare names without `/` match at any depth; patterns with `/` match from the top folder. Supports `*`, `**`, `?`, `[a-z]`, `{a,b}`, nested `{a,{b,c}}` (max 256 expansions), and `a|b`. Bash extglobs like `!(...)` are treated literally and match nothing."
                    },
                    "exclude": {
                        "type": "string",
                        "description": "Optional glob pattern of files or folders to exclude (default none — nothing is excluded unless you specify it). Supports `*`, `**`, `?`, `[a-z]`, `{a,b}`, and `a|b`, e.g. `node_modules|target|dist` or `{node_modules,dist}/**`. Excluded directories are pruned before descending so they do not spend entry budget."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum matching file paths to return. Default and ceiling: find_files results in <status>. Use a smaller limit when you only need to check whether matching files exist."
                    }
                }),
                &["pattern"],
            ),
        }
    }

    fn reaches(&self, args: &Value) -> Vec<String> {
        super::outside_paths(args, &["pattern"])
    }

    fn preview(&self, args: &Value) -> String {
        let pattern = field_opt_str(args, "pattern").unwrap_or("");
        if pattern.is_empty() {
            "find files".into()
        } else {
            format!("find {pattern}")
        }
    }

    fn run(&self, ctx: &mut ToolCtx<'_>, args: &Value) -> Result<Outcome> {
        if ctx.cancelled() {
            return Err(crate::Error::Cancelled);
        }
        let raw = field_str(args, "pattern")?;
        let exclude = super::field_given_str(args, "exclude");
        let max_matches = self.0.config.number("find_files.matches") as usize;
        let limit = field_opt_u64(args, "limit")
            .map(|l| (l as usize).min(max_matches))
            .unwrap_or(max_matches);

        // One root, the workspace (owner, 2026-11-03): a directory is part of
        // the pattern (`src/**/*.rs`), which is how a model already spells one;
        // the old `path` argument was read as a file's path instead. The walk
        // starts in the folder the pattern names, and every match is named as
        // every tool names a path (`Jail::display`): from the workspace root,
        // or whole when it lies outside it.
        let scope = super::Scope::of(ctx.jail, raw)?;
        let walk_opts = Options::configured(&self.0.config).with_exclude(exclude);

        let mut hits: Vec<String> = Vec::new();
        let mut stats = None;
        if !scope.files.is_empty() {
            for file in &scope.files {
                let rel = ctx.jail.display(file);
                let name = file
                    .file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default();
                if walk_opts.exclude.iter().any(|g| {
                    if g.is_bare_name() {
                        g.matches(&name)
                    } else {
                        g.matches(&rel)
                    }
                }) {
                    continue;
                }
                hits.push(rel);
                if hits.len() >= limit {
                    break;
                }
            }
        } else if let Some(file) = &scope.file {
            let rel = ctx.jail.display(file);
            let name = file
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_default();
            if !walk_opts.exclude.iter().any(|g| {
                if g.is_bare_name() {
                    g.matches(&name)
                } else {
                    g.matches(&rel)
                }
            }) {
                hits.push(rel);
            }
        } else {
            stats = Some(walk::walk(&scope.dir, &walk_opts, |e| {
                if scope.glob.as_ref().is_none_or(|glob| glob.matches(&e.rel)) {
                    hits.push(ctx.jail.display(&e.path));
                }
                hits.len() < limit && !ctx.cancelled()
            })?);
        }

        let mut out = format!("=== {raw} — {} match(es) ===\n", hits.len());
        for h in &hits {
            out.push_str(h);
            out.push('\n');
        }
        let mut notices: Vec<String> = Vec::new();
        if hits.len() == limit {
            notices.push(super::notice::inline(&format!(
                "The search stopped at {limit} matches."
            )));
        }
        // A walk that ran out of its bounds found less than there is, and says
        // so: a silent stop reads as "no such file".
        if let Some(cut) = stats.as_ref().and_then(|stats| {
            super::walk_stopped(
                &self.0.config,
                stats,
                "name a folder in the pattern, as in src/**/*.rs, to look only there.",
            )
        }) {
            notices.push(cut);
        }
        let notice = if notices.is_empty() {
            String::new()
        } else {
            format!("{}\n\n", notices.join("\n"))
        };

        let max_chars = self.0.config.number("find_files.max_output_chars") as usize;
        let content = super::cap(out, max_chars);

        let summary = format!("found {}", plural(hits.len(), "match"));
        Ok(Outcome::new(summary, format!("{notice}{content}"))
            .with_detail(json!({ "matches": hits.len() })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_files_declaration_explains_wildcards_and_braces() {
        let tool = FindFiles(std::sync::Arc::new(crate::limits::Limits::default()));
        let decl = tool.declaration();
        assert!(decl.description.contains("brace expansions ({a,b})"));
        assert!(decl.description.contains("alternatives (a|b)"));
        let pattern_desc = decl.parameters["properties"]["pattern"]["description"]
            .as_str()
            .unwrap();
        assert!(pattern_desc.contains("*.{ts,tsx}"));
        assert!(pattern_desc.contains("{package.json,README.md}"));
    }
}
