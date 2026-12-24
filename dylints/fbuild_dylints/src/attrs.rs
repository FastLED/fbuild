//! Attribute helpers shared by every lint in this library.
//!
//! rustc 1.102 lowered attributes into `rustc_attr_ir::Attribute`: a tool
//! attribute keeps its raw path (`AttrPath`) and tokens (`AttrArgs`), while a
//! built-in attribute such as `cfg` becomes a semantic `AttributeKind`. The
//! helpers here are the only supported way to ask "is this `cfg(test)`" and
//! "is this `#[tokio::test(flavor = "multi_thread")]`", so no lint reaches
//! into either representation on its own.

use rustc_ast::token::{LitKind, Token, TokenKind};
use rustc_ast::tokenstream::{TokenStream, TokenTree};
use rustc_attr_ir::{AttrArgs, Attribute, AttributeKind};
use rustc_hir::{HirId, ItemKind, Node};
use rustc_lint::LateContext;
use rustc_span::symbol::{Symbol, sym};

/// True when the attribute carries `cfg(test)` (directly or inside an
/// `all`/`any`/`not` combinator).
pub fn is_cfg_test(attr: &Attribute) -> bool {
    match attr {
        Attribute::Parsed(AttributeKind::CfgTrace(entries))
        | Attribute::Parsed(AttributeKind::CfgAttrTrace(entries)) => {
            entries.iter().any(|(entry, _)| cfg_entry_names_test(entry))
        }
        _ => false,
    }
}

/// Is this node test code: under a `#[cfg(test)]` item, or in a module named
/// like one (`tests`, `*_test`, `*_tests`)?
pub fn owned_by_cfg_test_module(cx: &LateContext<'_>, hir_id: HirId) -> bool {
    std::iter::once(hir_id)
        .chain(cx.tcx.hir_parent_id_iter(hir_id))
        .any(|id| cx.tcx.hir_attrs(id).iter().any(is_cfg_test) || is_test_module_node(cx, id))
}

fn is_test_module_node(cx: &LateContext<'_>, hir_id: HirId) -> bool {
    let Node::Item(item) = cx.tcx.hir_node(hir_id) else {
        return false;
    };
    let ItemKind::Mod(ident, _) = item.kind else {
        return false;
    };
    let name = ident.name.as_str();
    name == "tests" || name.ends_with("_tests") || name.ends_with("_test")
}

fn cfg_entry_names_test(entry: &rustc_ast::attr::data_structures::CfgEntry) -> bool {
    use rustc_ast::attr::data_structures::CfgEntry;
    match entry {
        CfgEntry::All(entries, _) | CfgEntry::Any(entries, _) => {
            entries.iter().any(cfg_entry_names_test)
        }
        CfgEntry::Not(entry, _) => cfg_entry_names_test(entry),
        CfgEntry::NameValue { name, value, .. } => *name == sym::test && value.is_none(),
        CfgEntry::Bool(..) | CfgEntry::Version(..) => false,
    }
}

/// The raw path segments of a tool attribute (`#[tokio::test]` ->
/// `["tokio", "test"]`), or `None` for a built-in attribute.
pub fn tool_path(attr: &Attribute) -> Option<&[Symbol]> {
    match attr {
        Attribute::Tool(item) => Some(&item.path.segments),
        _ => None,
    }
}

/// True when the tool attribute's argument list contains
/// `flavor = "multi_thread"`.
pub fn has_multi_thread_flavor(attr: &Attribute) -> bool {
    let Attribute::Tool(item) = attr else {
        return false;
    };
    let AttrArgs::Delimited(args) = &item.args else {
        return false;
    };
    let tokens = flatten(&args.tokens);
    let mut index = 0;
    while index < tokens.len() {
        let is_flavor = matches!(
            tokens[index],
            TokenTree::Token(Token { kind: TokenKind::Ident(name, _), .. }, _)
                if name.as_str() == "flavor"
        );
        if is_flavor {
            let eq = tokens.get(index + 1).is_some_and(|tree| {
                matches!(
                    tree,
                    TokenTree::Token(
                        Token {
                            kind: TokenKind::Eq,
                            ..
                        },
                        _
                    )
                )
            });
            let multi_thread = tokens.get(index + 2).is_some_and(|tree| {
                matches!(
                    tree,
                    TokenTree::Token(
                        Token {
                            kind: TokenKind::Literal(lit),
                            ..
                        },
                        _,
                    ) if lit.kind == LitKind::Str && lit.symbol.as_str() == "multi_thread"
                )
            });
            if eq && multi_thread {
                return true;
            }
        }
        index += 1;
    }
    false
}

fn flatten(stream: &TokenStream) -> Vec<&TokenTree> {
    let mut flat: Vec<&TokenTree> = Vec::new();
    for tree in stream.iter() {
        match tree {
            TokenTree::Delimited(_, _, _, inner) => flat.extend(flatten(inner)),
            other => flat.push(other),
        }
    }
    flat
}
