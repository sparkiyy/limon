use crate::config::LimonConfig;
use crate::env_transform::{transform_env, ResolvedEnv};
use full_moon::ast::punctuated::{Pair, Punctuated};
use full_moon::ast::{Call, Expression, FunctionArgs, FunctionCall, Prefix, Suffix, VarExpression};
use full_moon::tokenizer::{Token, TokenType};
use full_moon::visitors::VisitorMut;
use full_moon::ShortString;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
pub enum TransformError {
    Parse(Vec<full_moon::Error>),
    UnresolvedAliases(Vec<(String, usize)>),
    RelativeAliasErrors(Vec<(String, usize, String)>),
}

fn is_init_file(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    if stem.eq_ignore_ascii_case("init") {
        return true;
    }
    match stem.split_once('.') {
        Some((prefix, suffix)) => {
            prefix.eq_ignore_ascii_case("init")
                && (suffix.eq_ignore_ascii_case("client")
                    || suffix.eq_ignore_ascii_case("server"))
        }
        None => false,
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(normalized.components().next_back(), Some(Component::Normal(_))) {
                    normalized.pop();
                } else if !matches!(
                    normalized.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    normalized.push(comp.as_os_str());
                }
            }
            Component::Normal(c) => normalized.push(c),
        }
    }
    normalized
}

fn resolve_abs_path(path: &Path, base_dir: Option<&Path>) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(base) = base_dir {
        base.join(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };

    joined
        .canonicalize()
        .unwrap_or_else(|_| normalize_path(&joined))
}

fn path_with_suffix(base: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn module_target_exists(target_base: &Path) -> bool {
    path_with_suffix(target_base, ".luau").is_file()
        || path_with_suffix(target_base, ".lua").is_file()
        || target_base.join("init.luau").is_file()
        || target_base.join("init.lua").is_file()
}

fn to_posix_path(path: &Path) -> String {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => parts.push(".".to_string()),
            Component::ParentDir => parts.push("..".to_string()),
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            _ => {}
        }
    }
    parts.join("/")
}

fn diff_relative_path(from_dir: &Path, to_path: &Path) -> PathBuf {
    let from_comps: Vec<Component<'_>> = from_dir.components().collect();
    let to_comps: Vec<Component<'_>> = to_path.components().collect();

    let mut common = 0;
    while common < from_comps.len()
        && common < to_comps.len()
        && from_comps[common] == to_comps[common]
    {
        common += 1;
    }

    let mut rel = PathBuf::new();
    for _ in common..from_comps.len() {
        rel.push("..");
    }
    for comp in &to_comps[common..] {
        rel.push(comp.as_os_str());
    }
    rel
}

/// Resolves a relative alias require (`@alias` or `@alias/subpath`) to a Luau
/// require-by-string path (`./...`, `../...`, or `@self/...`) relative to `source_file`.
pub fn resolve_relative_alias(
    source_file: &Path,
    alias_name: &str,
    alias_root_raw: &Path,
    config_dir: Option<&Path>,
    subpath: Option<&str>,
) -> Result<String, String> {
    let source_abs = resolve_abs_path(source_file, config_dir);
    let alias_root = resolve_abs_path(alias_root_raw, config_dir);

    if !source_abs.starts_with(&alias_root) {
        return Err(format!(
            "cannot use '@{}' from outside '{}'",
            alias_name,
            alias_root_raw.display()
        ));
    }

    let trimmed_sub = subpath
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty());

    let target_base = match trimmed_sub {
        Some(sub) => normalize_path(&alias_root.join(sub)),
        None => alias_root.clone(),
    };

    if !target_base.starts_with(&alias_root) {
        return Err(format!(
            "target path for '@{}{}' escapes alias root '{}'",
            alias_name,
            trimmed_sub.map(|s| format!("/{}", s)).unwrap_or_default(),
            alias_root_raw.display()
        ));
    }

    if !module_target_exists(&target_base) {
        return Err(format!(
            "target module for '@{}{}' does not exist under '{}'",
            alias_name,
            trimmed_sub.map(|s| format!("/{}", s)).unwrap_or_default(),
            alias_root_raw.display()
        ));
    }

    let source_dir = source_abs.parent().unwrap_or(&source_abs);

    if is_init_file(&source_abs) {
        if let Ok(child_rel) = target_base.strip_prefix(source_dir)
            && !child_rel.as_os_str().is_empty()
        {
            return Ok(format!("@self/{}", to_posix_path(child_rel)));
        }
        let start_dir = source_dir.parent().unwrap_or(source_dir);
        let rel_str = to_posix_path(&diff_relative_path(start_dir, &target_base));
        return if rel_str.starts_with("./") || rel_str.starts_with("../") {
            Ok(rel_str)
        } else {
            Ok(format!("./{}", rel_str))
        };
    }

    let rel_str = to_posix_path(&diff_relative_path(source_dir, &target_base));
    if rel_str.starts_with("./") || rel_str.starts_with("../") {
        Ok(rel_str)
    } else {
        Ok(format!("./{}", rel_str))
    }
}

pub struct RequireAliasReplacer<'a> {
    pub alias_expansions: &'a HashMap<String, String>,
    pub relative_aliases: Option<&'a HashMap<String, String>>,
    pub source_file: Option<&'a Path>,
    pub config_dir: Option<&'a Path>,
    pub strict: bool,
    pub unresolved_aliases: Vec<(String, usize)>,
    pub relative_alias_errors: Vec<(String, usize, String)>,
    pub modified: bool,
}

impl<'a> RequireAliasReplacer<'a> {
    #[cfg(test)]
    pub fn with_strict(alias_expansions: &'a HashMap<String, String>, strict: bool) -> Self {
        Self {
            alias_expansions,
            relative_aliases: None,
            source_file: None,
            config_dir: None,
            strict,
            unresolved_aliases: Vec::new(),
            relative_alias_errors: Vec::new(),
            modified: false,
        }
    }

    pub fn with_relative_aliases(
        alias_expansions: &'a HashMap<String, String>,
        relative_aliases: &'a HashMap<String, String>,
        source_file: Option<&'a Path>,
        config_dir: Option<&'a Path>,
        strict: bool,
    ) -> Self {
        Self {
            alias_expansions,
            relative_aliases: Some(relative_aliases),
            source_file,
            config_dir,
            strict,
            unresolved_aliases: Vec::new(),
            relative_alias_errors: Vec::new(),
            modified: false,
        }
    }

    fn expand_string_literal(&mut self, token: &Token) -> Option<Token> {
        let (literal, multi_line_depth, quote_type) = match token.token_type() {
            TokenType::StringLiteral {
                literal,
                multi_line_depth,
                quote_type,
            } => (literal, *multi_line_depth, *quote_type),
            _ => return None,
        };

        let lit_str = literal.as_str();
        let alias_part = lit_str.strip_prefix('@')?;

        let (alias_name, subpath) = match alias_part.split_once('/') {
            Some((name, rest)) => (name, Some(rest)),
            None => (alias_part, None),
        };

        // Ignore built-in Luau / Roblox aliases
        if alias_name == "game" || alias_name == "self" {
            return None;
        }

        // Check [relative_aliases] first
        if let Some(rel_map) = self.relative_aliases
            && let Some(alias_root) = rel_map.get(alias_name)
        {
            let line = token.start_position().line();
            let Some(source_file) = self.source_file else {
                self.relative_alias_errors.push((
                    alias_name.to_string(),
                    line,
                    "source file path is required to resolve relative alias".to_string(),
                ));
                return None;
            };

            match resolve_relative_alias(
                source_file,
                alias_name,
                Path::new(alias_root),
                self.config_dir,
                subpath,
            ) {
                Ok(expanded) => {
                    self.modified = true;
                    return Some(Token::new(TokenType::StringLiteral {
                        literal: ShortString::new(&expanded),
                        multi_line_depth,
                        quote_type,
                    }));
                }
                Err(msg) => {
                    self.relative_alias_errors
                        .push((alias_name.to_string(), line, msg));
                    return None;
                }
            }
        }

        // Must have an expansion defined in limon.toml
        let Some(replacement) = self.alias_expansions.get(alias_name) else {
            if self.strict {
                self.unresolved_aliases
                    .push((alias_name.to_string(), token.start_position().line()));
            }
            return None;
        };

        let expanded = match subpath {
            Some(sub) => {
                let trimmed_rep = replacement.trim_end_matches('/');
                let trimmed_sub = sub.trim_start_matches('/');
                format!("{}/{}", trimmed_rep, trimmed_sub)
            }
            None => replacement.clone(),
        };

        self.modified = true;

        Some(Token::new(TokenType::StringLiteral {
            literal: ShortString::new(&expanded),
            multi_line_depth,
            quote_type,
        }))
    }

    fn transform_require_suffixes<'s>(
        &mut self,
        prefix: &Prefix,
        suffixes: impl Iterator<Item = &'s Suffix>,
    ) -> Option<Vec<Suffix>> {
        let is_require = match prefix {
            Prefix::Name(name_tok) => name_tok.token().to_string().trim() == "require",
            _ => false,
        };

        if !is_require {
            return None;
        }

        let mut new_suffixes = Vec::new();
        let mut first_call_handled = false;
        let mut changed_any = false;

        for suffix in suffixes {
            #[allow(clippy::collapsible_if)]
            if !first_call_handled {
                if let Suffix::Call(Call::AnonymousCall(args)) = suffix {
                    first_call_handled = true;
                    let (new_args, changed) = match &**args {
                        FunctionArgs::Parentheses {
                            arguments,
                            parentheses,
                        } => {
                            let mut new_arguments = Punctuated::new();
                            let mut is_first_arg = true;
                            let mut arg_changed = false;

                            for pair in arguments.pairs() {
                                let expr = pair.value();
                                let new_expr = if is_first_arg {
                                    is_first_arg = false;
                                    match expr {
                                        Expression::String(tok_ref) => {
                                            if let Some(new_tok) =
                                                self.expand_string_literal(tok_ref.token())
                                            {
                                                arg_changed = true;
                                                Expression::String(tok_ref.with_token(new_tok))
                                            } else {
                                                expr.clone()
                                            }
                                        }
                                        other => other.clone(),
                                    }
                                } else {
                                    expr.clone()
                                };

                                match pair.punctuation() {
                                    Some(punct) => new_arguments
                                        .push(Pair::Punctuated(new_expr, punct.clone())),
                                    None => new_arguments.push(Pair::End(new_expr)),
                                }
                            }

                            (
                                FunctionArgs::Parentheses {
                                    parentheses: parentheses.clone(),
                                    arguments: new_arguments,
                                },
                                arg_changed,
                            )
                        }
                        FunctionArgs::String(tok_ref) => {
                            if let Some(new_tok) = self.expand_string_literal(tok_ref.token()) {
                                (FunctionArgs::String(tok_ref.with_token(new_tok)), true)
                            } else {
                                (FunctionArgs::String(tok_ref.clone()), false)
                            }
                        }
                        other => (other.clone(), false),
                    };

                    if changed {
                        changed_any = true;
                    }
                    new_suffixes.push(Suffix::Call(Call::AnonymousCall(Box::new(new_args))));
                    continue;
                }
            }
            new_suffixes.push(suffix.clone());
        }

        if changed_any {
            Some(new_suffixes)
        } else {
            None
        }
    }
}

impl<'a> VisitorMut for RequireAliasReplacer<'a> {
    fn visit_function_call_end(&mut self, call: FunctionCall) -> FunctionCall {
        if let Some(new_suffixes) = self.transform_require_suffixes(call.prefix(), call.suffixes()) {
            call.with_suffixes(new_suffixes)
        } else {
            call
        }
    }

    fn visit_var_expression_end(&mut self, var_expr: VarExpression) -> VarExpression {
        if let Some(new_suffixes) =
            self.transform_require_suffixes(var_expr.prefix(), var_expr.suffixes())
        {
            var_expr.with_suffixes(new_suffixes)
        } else {
            var_expr
        }
    }
}

/// Transforms Luau code by expanding alias requires defined directly in `limon.toml`,
/// optionally failing on unresolved aliases when `strict` is `true`.
#[cfg(test)]
pub fn transform_luau_aliases(
    code: &str,
    alias_expansions: &HashMap<String, String>,
    strict: bool,
) -> Result<(String, bool), TransformError> {
    if alias_expansions.is_empty() && !strict {
        return Ok((code.to_string(), false));
    }

    let ast = full_moon::parse(code).map_err(TransformError::Parse)?;
    let mut replacer = RequireAliasReplacer::with_strict(alias_expansions, strict);
    let new_ast = replacer.visit_ast(ast);

    if !replacer.unresolved_aliases.is_empty() {
        return Err(TransformError::UnresolvedAliases(
            replacer.unresolved_aliases,
        ));
    }

    if replacer.modified {
        Ok((new_ast.to_string(), true))
    } else {
        Ok((code.to_string(), false))
    }
}

/// Transforms Luau code by expanding alias requires defined directly in `limon.toml`.
/// Returns `(transformed_code, was_modified)` or error if parsing fails.
#[cfg(test)]
pub fn transform_luau(
    code: &str,
    alias_expansions: &HashMap<String, String>,
) -> Result<(String, bool), Vec<full_moon::Error>> {
    match transform_luau_aliases(code, alias_expansions, false) {
        Ok(res) => Ok(res),
        Err(TransformError::Parse(errs)) => Err(errs),
        Err(TransformError::UnresolvedAliases(_) | TransformError::RelativeAliasErrors(_)) => {
            unreachable!()
        }
    }
}

/// Transforms Luau code using full `LimonConfig` (env injection + DCE first, then require aliases).
pub fn transform_luau_with_config(
    code: &str,
    config: &LimonConfig,
    resolved_env: Option<&ResolvedEnv<'_>>,
    source_path: Option<&Path>,
) -> Result<(String, bool), TransformError> {
    let mut current = code.to_string();

    if let (Some(env_cfg), Some(resolved)) = (config.active_env(), resolved_env) {
        let (env_out, _) =
            transform_env(&current, env_cfg, resolved).map_err(TransformError::Parse)?;
        current = env_out;
    }

    if !config.aliases.is_empty() || !config.relative_aliases.is_empty() || config.strict {
        let ast = full_moon::parse(&current).map_err(TransformError::Parse)?;
        let mut replacer = RequireAliasReplacer::with_relative_aliases(
            &config.aliases,
            &config.relative_aliases,
            source_path,
            config.config_dir.as_deref(),
            config.strict,
        );
        let new_ast = replacer.visit_ast(ast);

        if !replacer.relative_alias_errors.is_empty() {
            return Err(TransformError::RelativeAliasErrors(
                replacer.relative_alias_errors,
            ));
        }

        if !replacer.unresolved_aliases.is_empty() {
            return Err(TransformError::UnresolvedAliases(
                replacer.unresolved_aliases,
            ));
        }

        if replacer.modified {
            current = new_ast.to_string();
        }
    }

    let modified = current != code;
    Ok((current, modified))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transform_requires() {
        let mut expansions = HashMap::new();
        expansions.insert(
            "pkg".to_string(),
            "@game/ReplicatedStorage/Packages".to_string(),
        );
        expansions.insert(
            "utils".to_string(),
            "@game/ReplicatedStorage/Utils".to_string(),
        );

        let input = r#"
-- comments should be preserved
local A = require("@pkg/Roact")
local B = require '@pkg'
local C = require "@game/ReplicatedStorage/Packages/Roact"
local D = require("@utils/Math").round
local E = require("@unknown/Something")
local F = other_function("@pkg/DoNotTouch")
local G = require "@pkg/DirectString"
local H = require("@pkg/Chain"):Init()
"#;

        let (output, modified) =
            transform_luau(input, &expansions).expect("transform failed");

        assert!(modified);
        assert!(output.contains(r#"local A = require("@game/ReplicatedStorage/Packages/Roact")"#));
        assert!(output.contains(r#"local B = require '@game/ReplicatedStorage/Packages'"#));
        assert!(output.contains(r#"local C = require "@game/ReplicatedStorage/Packages/Roact""#));
        assert!(output.contains(r#"local D = require("@game/ReplicatedStorage/Utils/Math").round"#));
        assert!(output.contains(r#"local E = require("@unknown/Something")"#));
        assert!(output.contains(r#"local F = other_function("@pkg/DoNotTouch")"#));
        assert!(output.contains(r#"local G = require "@game/ReplicatedStorage/Packages/DirectString""#));
        assert!(output.contains(r#"local H = require("@game/ReplicatedStorage/Packages/Chain"):Init()"#));
        assert!(output.contains("-- comments should be preserved"));
    }

    #[test]
    fn test_trailing_slash_normalization() {
        let mut expansions = HashMap::new();
        expansions.insert(
            "pkg".to_string(),
            "@game/ReplicatedStorage/Packages/".to_string(),
        );

        let input = r#"local A = require("@pkg/Sub")"#;
        let (output, modified) =
            transform_luau(input, &expansions).expect("transform failed");
        assert!(modified);
        assert_eq!(
            output,
            r#"local A = require("@game/ReplicatedStorage/Packages/Sub")"#
        );
    }

    #[test]
    fn test_strict_aliases_and_self_builtin() {
        let mut expansions = HashMap::new();
        expansions.insert(
            "pkg".to_string(),
            "@game/ReplicatedStorage/Packages".to_string(),
        );

        let ok_code = r#"
local A = require("@pkg/Roact")
local B = require("@game/ReplicatedStorage/Shared")
local C = require("@self/Child")
"#;
        let (out, modified) =
            transform_luau_aliases(ok_code, &expansions, true).expect("strict should succeed");
        assert!(modified);
        assert!(out.contains(r#"require("@game/ReplicatedStorage/Packages/Roact")"#));
        assert!(out.contains(r#"require("@self/Child")"#));

        let bad_code = "local A = require(\"@pkg/Ok\")\nlocal B = require(\"@typo/Missing\")\n";
        let err = transform_luau_aliases(bad_code, &expansions, true)
            .expect_err("strict should fail on @typo");
        match err {
            TransformError::UnresolvedAliases(list) => {
                assert_eq!(list, vec![("typo".to_string(), 2)]);
            }
            other => panic!("unexpected error: {:?}", other),
        }

        // Empty aliases with strict = true allows @game/@self and rejects @missing
        let empty = HashMap::new();
        let builtin_only = r#"
local G = require("@game/A")
local S = require("@self/B")
"#;
        assert!(transform_luau_aliases(builtin_only, &empty, true).is_ok());

        let missing_with_empty = "local M = require(\"@missing/Lib\")";
        assert!(matches!(
            transform_luau_aliases(missing_with_empty, &empty, true),
            Err(TransformError::UnresolvedAliases(v)) if v == vec![("missing".to_string(), 1)]
        ));
    }

    #[test]
    fn test_strict_aliases_ignores_dead_env_branch() {
        use crate::config::EnvConfig;

        let mut aliases = HashMap::new();
        aliases.insert(
            "pkg".to_string(),
            "@game/ReplicatedStorage/Packages".to_string(),
        );

        let config = LimonConfig {
            strict: true,
            aliases,
            env: Some(EnvConfig::default()),
            ..LimonConfig::default()
        };

        let code = "\
if _G.DEV then
    local Dev = require(\"@dev_only/Inspector\")
    Dev.open()
else
    local Prod = require(\"@pkg/Prod\")
    Prod.run()
end
";
        let vars = HashMap::from([("DEV".to_string(), "false".to_string())]);
        let env_cfg = config.active_env().unwrap();
        let resolved = ResolvedEnv::new(env_cfg, &vars).unwrap();

        let (out, modified) =
            transform_luau_with_config(code, &config, Some(&resolved), None)
                .expect("dead branch ignored");
        assert!(modified);
        assert!(!out.contains("dev_only"));
        assert!(out.contains(r#"require("@game/ReplicatedStorage/Packages/Prod")"#));
    }

    #[test]
    fn test_relative_alias_resolution_and_errors() {
        let base = std::env::temp_dir().join(format!(
            "limon_unit_rel_alias_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("src/client/features/menus/config")).unwrap();
        std::fs::create_dir_all(base.join("src/client/features/menus/shop/details")).unwrap();
        std::fs::create_dir_all(base.join("src/client/features/ui/components")).unwrap();
        std::fs::create_dir_all(base.join("src/client/features/combat/combatProvider")).unwrap();
        std::fs::create_dir_all(base.join("src/client/features/audio")).unwrap();
        std::fs::create_dir_all(base.join("src/server")).unwrap();

        std::fs::write(base.join("src/client/init.luau"), "return {}\n").unwrap();
        std::fs::write(base.join("src/client/inputActions.luau"), "return {}\n").unwrap();
        std::fs::write(
            base.join("src/client/features/menus/config/configView.luau"),
            "return {}\n",
        )
        .unwrap();
        std::fs::write(
            base.join("src/client/features/menus/config/toggle.luau"),
            "return {}\n",
        )
        .unwrap();
        std::fs::write(
            base.join("src/client/features/menus/menus.luau"),
            "return {}\n",
        )
        .unwrap();
        std::fs::write(
            base.join("src/client/features/menus/shop/details/weaponDetails.luau"),
            "return {}\n",
        )
        .unwrap();
        std::fs::write(
            base.join("src/client/features/ui/components/container.luau"),
            "return {}\n",
        )
        .unwrap();
        std::fs::write(
            base.join("src/client/features/combat/combatProvider/init.luau"),
            "return {}\n",
        )
        .unwrap();
        std::fs::write(
            base.join("src/client/features/combat/combatProvider/dash.luau"),
            "return {}\n",
        )
        .unwrap();
        std::fs::write(
            base.join("src/client/features/audio/soundProvider.luau"),
            "return {}\n",
        )
        .unwrap();
        std::fs::write(base.join("src/server/main.luau"), "return {}\n").unwrap();

        let alias_root = Path::new("src/client");

        assert_eq!(
            resolve_relative_alias(
                &base.join("src/client/features/menus/config/toggle.luau"),
                "client",
                alias_root,
                Some(&base),
                Some("features/ui/components/container"),
            )
            .unwrap(),
            "../../ui/components/container"
        );

        assert_eq!(
            resolve_relative_alias(
                &base.join("src/client/features/menus/shop/details/weaponDetails.luau"),
                "client",
                alias_root,
                Some(&base),
                Some("inputActions"),
            )
            .unwrap(),
            "../../../../inputActions"
        );

        assert_eq!(
            resolve_relative_alias(
                &base.join("src/client/features/menus/menus.luau"),
                "client",
                alias_root,
                Some(&base),
                Some("features/menus/config/configView"),
            )
            .unwrap(),
            "./config/configView"
        );

        assert_eq!(
            resolve_relative_alias(
                &base.join("src/client/features/combat/combatProvider/init.luau"),
                "client",
                alias_root,
                Some(&base),
                Some("features/combat/combatProvider/dash"),
            )
            .unwrap(),
            "@self/dash"
        );

        assert_eq!(
            resolve_relative_alias(
                &base.join("src/client/features/combat/combatProvider/init.luau"),
                "client",
                alias_root,
                Some(&base),
                Some("features/audio/soundProvider"),
            )
            .unwrap(),
            "../audio/soundProvider"
        );

        assert_eq!(
            resolve_relative_alias(
                &base.join("src/client/features/menus/menus.luau"),
                "client",
                alias_root,
                Some(&base),
                None,
            )
            .unwrap(),
            "../.."
        );

        // Outside boundary (server using @client)
        assert!(resolve_relative_alias(
            &base.join("src/server/main.luau"),
            "client",
            alias_root,
            Some(&base),
            Some("inputActions"),
        )
        .is_err());

        // Path traversal escaping alias root
        assert!(resolve_relative_alias(
            &base.join("src/client/features/menus/menus.luau"),
            "client",
            alias_root,
            Some(&base),
            Some("../server/main"),
        )
        .is_err());

        // Missing target module
        assert!(resolve_relative_alias(
            &base.join("src/client/features/menus/menus.luau"),
            "client",
            alias_root,
            Some(&base),
            Some("features/missing"),
        )
        .is_err());

        // UTF-8 filename safety (must not panic on byte-slicing)
        assert!(!is_init_file(Path::new("é_á_í.luau")));
        assert!(is_init_file(Path::new("init.luau")));
        assert!(is_init_file(Path::new("init.client.luau")));
        assert!(is_init_file(Path::new("init.server.luau")));
        assert!(!is_init_file(Path::new("init.spec.luau")));

        // Module with dots in filename (e.g. stories/menus.story.luau)
        std::fs::create_dir_all(base.join("src/client/stories")).unwrap();
        std::fs::write(base.join("src/client/stories/menus.story.luau"), "return {}\n").unwrap();
        assert_eq!(
            resolve_relative_alias(
                &base.join("src/client/features/menus/menus.luau"),
                "client",
                Path::new("src/client/"), // trailing slash in alias root
                Some(&base),
                Some("stories/menus.story"),
            )
            .unwrap(),
            "../../stories/menus.story"
        );

        // init.client.luau resolves children via @self/
        std::fs::write(
            base.join("src/client/features/combat/combatProvider/init.client.luau"),
            "return {}\n",
        )
        .unwrap();
        assert_eq!(
            resolve_relative_alias(
                &base.join("src/client/features/combat/combatProvider/init.client.luau"),
                "client",
                alias_root,
                Some(&base),
                Some("features/combat/combatProvider/dash"),
            )
            .unwrap(),
            "@self/dash"
        );

        // init.luau self-require edge case
        assert_eq!(
            resolve_relative_alias(
                &base.join("src/client/init.luau"),
                "client",
                alias_root,
                Some(&base),
                None,
            )
            .unwrap(),
            "./client"
        );

        // Dead env branch with invalid @client/missing must be ignored
        let mut rel_aliases = HashMap::new();
        rel_aliases.insert("client".to_string(), "src/client".to_string());
        let cfg = LimonConfig {
            relative_aliases: rel_aliases,
            env: Some(crate::config::EnvConfig::default()),
            config_dir: Some(base.clone()),
            ..LimonConfig::default()
        };
        let vars = HashMap::from([("DEV".to_string(), "false".to_string())]);
        let resolved = ResolvedEnv::new(cfg.active_env().unwrap(), &vars).unwrap();
        let dce_code = "\
if _G.DEV then
    local Missing = require(\"@client/features/does_not_exist\")
end
local Ok = require '@client/inputActions'
local Chained = require(\"@client/features/audio/soundProvider\"):Init()
";
        let (dce_out, dce_mod) = transform_luau_with_config(
            dce_code,
            &cfg,
            Some(&resolved),
            Some(&base.join("src/client/features/menus/menus.luau")),
        )
        .expect("dead branch with missing relative alias should be ignored");
        assert!(dce_mod);
        assert!(!dce_out.contains("does_not_exist"));
        assert!(dce_out.contains("require '../../inputActions'"));
        assert!(dce_out.contains(r#"require("../audio/soundProvider"):Init()"#));

        // Config validation rejects empty path and reserved names
        let empty_path_cfg = LimonConfig {
            relative_aliases: HashMap::from([("client".to_string(), "   ".to_string())]),
            ..LimonConfig::default()
        };
        assert!(empty_path_cfg.validate().is_err());

        let reserved_cfg = LimonConfig {
            relative_aliases: HashMap::from([("self".to_string(), "src/client".to_string())]),
            ..LimonConfig::default()
        };
        assert!(reserved_cfg.validate().is_err());

        let _ = std::fs::remove_dir_all(&base);
    }
}
