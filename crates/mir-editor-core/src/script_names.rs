//! Source references to MIR event and timer names that can be resolved without running Rust.

use mir_engine::Project;
use std::{collections::BTreeMap, ops::Range};
use syn::{
    Expr, FnArg, Item, Lit, Pat, Type,
    spanned::Spanned,
    visit::{self, Visit},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resource {
    Event,
    Timer,
}

struct Reference {
    resource: Resource,
    name: String,
    bytes: Range<usize>,
}

pub(super) fn rename_events(source: &mut String, from: &str, to: &str) {
    let mut ranges: Vec<_> = references(source)
        .into_iter()
        .filter(|reference| reference.resource == Resource::Event && reference.name == from)
        .map(|reference| reference.bytes)
        .collect();
    ranges.sort_unstable_by_key(|bytes| bytes.start);
    ranges.dedup();
    for range in ranges.into_iter().rev() {
        source.replace_range(range, &format!("\"{to}\""));
    }
}

pub(super) fn timer_users(project: &Project, timer: &str) -> Vec<String> {
    project
        .scripts
        .iter()
        .filter_map(|(path, source)| {
            let usage = references(source)
                .into_iter()
                .filter(|reference| {
                    reference.resource == Resource::Timer && reference.name == timer
                })
                .min_by_key(|reference| reference.bytes.start)?;
            let line = source[..usage.bytes.start]
                .bytes()
                .filter(|&byte| byte == b'\n')
                .count()
                + 1;
            Some(format!("{path}:{line}"))
        })
        .collect()
}

#[derive(Clone, Default)]
enum Binding {
    #[default]
    Unknown,
    Game,
    Event,
    Events,
    Text(String),
}

#[derive(Default)]
struct ReboundTypes {
    game: bool,
    event: bool,
}

impl<'ast> Visit<'ast> for ReboundTypes {
    fn visit_item(&mut self, item: &'ast Item) {
        let name = match item {
            Item::Struct(item) => Some(&item.ident),
            Item::Enum(item) => Some(&item.ident),
            Item::Type(item) => Some(&item.ident),
            Item::Union(item) => Some(&item.ident),
            _ => None,
        };
        if let Some(name) = name {
            self.game |= name == "Game";
            self.event |= name == "Event";
        }
        visit::visit_item(self, item);
    }

    fn visit_use_rename(&mut self, item: &'ast syn::UseRename) {
        self.game |= item.rename == "Game" && item.ident != "Game";
        self.event |= item.rename == "Event" && item.ident != "Event";
    }
}

fn references(source: &str) -> Vec<Reference> {
    if !source.contains("emit") && !source.contains("user") && !source.contains("timer") {
        return Vec::new();
    }
    let Ok(file) = syn::parse_file(source) else {
        return Vec::new();
    };
    // syn removes the BOM and the text before the first newline of a shebang.
    let offset = source
        .strip_prefix('\u{feff}')
        .map_or(0, |rest| source.len() - rest.len())
        + file.shebang.as_ref().map_or(0, String::len);
    let mut rebound = ReboundTypes::default();
    rebound.visit_file(&file);
    let mut scan = Scan {
        source,
        offset,
        rebound,
        scopes: vec![Scope::default()],
        found: Vec::new(),
    };
    scan.items(file.items.iter());
    scan.visit_file(&file);
    scan.found
}

struct Scan<'a> {
    source: &'a str,
    offset: usize,
    rebound: ReboundTypes,
    scopes: Vec<Scope>,
    found: Vec<Reference>,
}

#[derive(Default)]
struct Scope {
    values: BTreeMap<String, Binding>,
    items: BTreeMap<String, Binding>,
    glob_import: bool,
    function: bool,
    module: bool,
}

impl Scan<'_> {
    fn scoped(&mut self, visit: impl FnOnce(&mut Self)) {
        self.scopes.push(Scope::default());
        visit(self);
        self.scopes.pop();
    }

    fn bind(&mut self, name: &syn::Ident, value: Binding) {
        self.scope().values.insert(name.to_string(), value);
    }

    fn scope(&mut self) -> &mut Scope {
        self.scopes.last_mut().expect("current scope")
    }

    fn items<'a>(&mut self, items: impl Iterator<Item = &'a Item>) {
        for item in items {
            match item {
                Item::Const(item) => {
                    let value = literal_text(&item.expr).map_or(Binding::Unknown, Binding::Text);
                    self.scope().items.insert(item.ident.to_string(), value);
                }
                Item::Use(item) => self.import(&item.tree),
                _ => {}
            }
        }
    }

    fn import(&mut self, tree: &syn::UseTree) {
        use syn::UseTree;
        let name = match tree {
            UseTree::Name(tree) => &tree.ident,
            UseTree::Rename(tree) => &tree.rename,
            UseTree::Path(tree) => return self.import(&tree.tree),
            UseTree::Group(tree) => {
                for tree in &tree.items {
                    self.import(tree);
                }
                return;
            }
            UseTree::Glob(_) => {
                self.scope().glob_import = true;
                return;
            }
        };
        self.scope()
            .items
            .insert(name.to_string(), Binding::Unknown);
    }

    fn lookup(&self, name: &str) -> Binding {
        let mut see_locals = true;
        for scope in self.scopes.iter().rev() {
            if see_locals && let Some(binding) = scope.values.get(name) {
                return binding.clone();
            }
            if let Some(binding) = scope.items.get(name) {
                return binding.clone();
            }
            if scope.glob_import || scope.module {
                break;
            }
            see_locals &= !scope.function;
        }
        Binding::Unknown
    }

    fn ty(&self, ty: &Type) -> Binding {
        match ty {
            Type::Reference(ty) => self.ty(&ty.elem),
            Type::Paren(ty) => self.ty(&ty.elem),
            Type::Path(ty) if ty.qself.is_none() => {
                let path = &ty.path.segments;
                let sdk = path
                    .first()
                    .is_some_and(|segment| segment.ident == "mir_script");
                match path.last().map(|segment| &segment.ident) {
                    Some(name)
                        if name == "Game" && (sdk || path.len() == 1 && !self.rebound.game) =>
                    {
                        Binding::Game
                    }
                    Some(name)
                        if name == "Event" && (sdk || path.len() == 1 && !self.rebound.event) =>
                    {
                        Binding::Event
                    }
                    _ => Binding::Unknown,
                }
            }
            _ => Binding::Unknown,
        }
    }

    fn binding(&self, expr: &Expr) -> Binding {
        match expr {
            Expr::Path(expr) if expr.qself.is_none() && expr.path.get_ident().is_some() => self
                .lookup(
                    &expr
                        .path
                        .get_ident()
                        .expect("simple identifier")
                        .to_string(),
                ),
            Expr::Reference(expr) => self.binding(&expr.expr),
            Expr::Paren(expr) => self.binding(&expr.expr),
            Expr::Group(expr) => self.binding(&expr.expr),
            Expr::Unary(expr) if matches!(expr.op, syn::UnOp::Deref(_)) => self.binding(&expr.expr),
            Expr::MethodCall(expr)
                if expr.method == "events"
                    && matches!(self.binding(&expr.receiver), Binding::Game) =>
            {
                Binding::Events
            }
            _ => literal_text(expr).map_or(Binding::Unknown, Binding::Text),
        }
    }

    fn pattern(&mut self, pat: &Pat, binding: Binding) {
        match pat {
            Pat::Ident(pat) => {
                let binding = if pat.mutability.is_some() && matches!(binding, Binding::Text(_)) {
                    Binding::Unknown
                } else {
                    binding
                };
                self.bind(&pat.ident, binding);
                if let Some((_, pat)) = &pat.subpat {
                    self.pattern(pat, Binding::Unknown);
                }
            }
            Pat::Type(pat) => {
                let typed = self.ty(&pat.ty);
                self.pattern(
                    &pat.pat,
                    if matches!(typed, Binding::Unknown) {
                        binding
                    } else {
                        typed
                    },
                );
            }
            _ => visit::visit_pat(self, pat),
        }
    }

    fn condition(&mut self, expr: &Expr) {
        match expr {
            Expr::Let(expr) => self.pattern(&expr.pat, Binding::Unknown),
            Expr::Binary(expr) if matches!(expr.op, syn::BinOp::And(_)) => {
                self.condition(&expr.left);
                self.condition(&expr.right);
            }
            _ => {}
        }
    }

    fn call(&mut self, method: &syn::Ident, receiver: Binding, arg: Option<&Expr>) {
        let resource = match (receiver, method.to_string().as_str()) {
            (Binding::Game, "emit" | "emit_to") | (Binding::Event, "user") => Resource::Event,
            (
                Binding::Game,
                "start_timer" | "start_timer_for" | "start_timer_on" | "cancel_timer"
                | "timer_remaining",
            ) => Resource::Timer,
            _ => return,
        };
        let Some(arg) = arg else { return };
        let arg = unwrapped(arg);
        let Binding::Text(name) = self.binding(arg) else {
            return;
        };
        let bytes = arg.span().byte_range();
        let bytes = bytes.start + self.offset..bytes.end + self.offset;
        if self
            .source
            .get(bytes.clone())
            .is_some_and(|text| !text.is_empty())
        {
            self.found.push(Reference {
                resource,
                name,
                bytes,
            });
        }
    }

    fn function(&mut self, sig: &syn::Signature, body: &syn::Block) {
        self.scoped(|scan| {
            scan.scope().function = true;
            for arg in &sig.inputs {
                if let FnArg::Typed(arg) = arg {
                    let binding = scan.ty(&arg.ty);
                    scan.pattern(&arg.pat, binding);
                }
            }
            scan.visit_block(body);
        });
    }
}

fn unwrapped(expr: &Expr) -> &Expr {
    match expr {
        Expr::Paren(expr) => unwrapped(&expr.expr),
        Expr::Group(expr) => unwrapped(&expr.expr),
        _ => expr,
    }
}

fn literal_text(expr: &Expr) -> Option<String> {
    if let Expr::Lit(syn::ExprLit {
        lit: Lit::Str(text),
        ..
    }) = unwrapped(expr)
    {
        Some(text.value())
    } else {
        None
    }
}

impl<'ast> Visit<'ast> for Scan<'_> {
    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.function(&item.sig, &item.block);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.function(&item.sig, &item.block);
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if let Some((_, items)) = &item.content {
            self.scoped(|scan| {
                scan.scope().module = true;
                scan.items(items.iter());
                for item in items {
                    scan.visit_item(item);
                }
            });
        }
    }

    fn visit_block(&mut self, node: &'ast syn::Block) {
        self.scoped(|scan| {
            scan.items(node.stmts.iter().filter_map(|stmt| match stmt {
                syn::Stmt::Item(item) => Some(item),
                _ => None,
            }));
            visit::visit_block(scan, node);
        });
    }

    fn visit_local(&mut self, node: &'ast syn::Local) {
        let binding = node.init.as_ref().map_or(Binding::Unknown, |init| {
            self.visit_expr(&init.expr);
            if let Some((_, branch)) = &init.diverge {
                self.visit_expr(branch);
            }
            self.binding(&init.expr)
        });
        self.pattern(&node.pat, binding);
    }

    fn visit_pat_ident(&mut self, node: &'ast syn::PatIdent) {
        self.bind(&node.ident, Binding::Unknown);
        visit::visit_pat_ident(self, node);
    }

    fn visit_expr_for_loop(&mut self, node: &'ast syn::ExprForLoop) {
        self.visit_expr(&node.expr);
        let binding = if matches!(self.binding(&node.expr), Binding::Events) {
            Binding::Event
        } else {
            Binding::Unknown
        };
        self.scoped(|scan| {
            scan.pattern(&node.pat, binding);
            scan.visit_block(&node.body);
        });
    }

    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        self.scoped(|scan| {
            for pat in &node.inputs {
                scan.pattern(pat, Binding::Unknown);
            }
            scan.visit_expr(&node.body);
        });
    }

    fn visit_arm(&mut self, node: &'ast syn::Arm) {
        self.scoped(|scan| visit::visit_arm(scan, node));
    }

    fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
        self.scoped(|scan| {
            scan.visit_expr(&node.cond);
            scan.condition(&node.cond);
            scan.visit_block(&node.then_branch);
        });
        if let Some((_, branch)) = &node.else_branch {
            self.visit_expr(branch);
        }
    }

    fn visit_expr_while(&mut self, node: &'ast syn::ExprWhile) {
        self.scoped(|scan| {
            scan.visit_expr(&node.cond);
            scan.condition(&node.cond);
            scan.visit_block(&node.body);
        });
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        self.call(
            &node.method,
            self.binding(&node.receiver),
            node.args.first(),
        );
        visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let Expr::Path(path) = &*node.func
            && path.qself.is_none()
            && path.path.segments.len() >= 2
            && let Some(receiver) = node.args.first()
        {
            let segments = &path.path.segments;
            let owner = &segments[segments.len() - 2].ident;
            let receiver = self.binding(receiver);
            if matches!(receiver, Binding::Game) && owner == "Game"
                || matches!(receiver, Binding::Event) && owner == "Event"
            {
                self.call(
                    &segments.last().expect("qualified method").ident,
                    receiver,
                    node.args.get(1),
                );
            }
        }
        visit::visit_expr_call(self, node);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renames_only_sdk_name_arguments_and_preserves_unicode_source() {
        let mut source = concat!(
            "\u{feff}#!/usr/bin/env mir\n",
            "use mir_script::prelude::*;\n",
            "const NAME: &str = r#\"door_bell\"#; // 벨\n",
            "fn update(game: &mut Game) {\n",
            "    let local = NAME;\n",
            "    game.emit(local).text(\"label\", \"door_bell\").send();\n",
            "    Game::emit(game, (\"door_bell\")).send();\n",
            "    for e in game.events() { e.user(\"door_bell\"); }\n",
            "    { let game = another(); game.emit(\"door_bell\"); }\n",
            "    { use other::NAME; game.emit(NAME); }\n",
            "}\n",
        )
        .replace('\n', "\r\n");
        let expected = source
            .replace("emit(local)", "emit(\"door_chime\")")
            .replace(
                "Game::emit(game, (\"door_bell\"))",
                "Game::emit(game, (\"door_chime\"))",
            )
            .replace("e.user(\"door_bell\")", "e.user(\"door_chime\")");
        rename_events(&mut source, "door_bell", "door_chime");
        assert_eq!(source, expected);
    }
}
