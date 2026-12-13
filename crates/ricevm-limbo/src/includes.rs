//! Include file processing.
//!
//! Reads `.m` module interface files, parses them, and populates
//! the symbol table with type and function declarations.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::ast::*;
use crate::codegen::{ConstVal, IotaCounter, fold_const_binary};
use crate::lexer::Lexer;
use crate::parser::Parser;
use crate::symtab::*;

/// Process all include directives in a source file.
pub fn process_includes(file: &SourceFile, symtab: &mut SymbolTable) {
    let mut visited = HashSet::new();
    for inc in &file.includes {
        process_include(&inc.path, None, symtab, &mut visited);
    }

    // Also process top-level module declarations from the source file itself
    for decl in &file.decls {
        if let Decl::Module(md) = decl {
            register_module_decl(md, symtab);
        }
        if let Decl::Var(v) = decl {
            for name in &v.names {
                let ty = resolve_ast_type(v.ty.as_ref(), symtab);
                symtab.define(name, Symbol::Var { ty });
            }
        }
        // `Decl::Import` is deliberately *not* handled here. Resolving it needs
        // the module-variable-to-module-type mapping and has to report an
        // unknown member as an error, so codegen owns it (`collect_imports`).
    }
}

fn process_include(
    path: &str,
    current_dir: Option<&Path>,
    symtab: &mut SymbolTable,
    visited: &mut HashSet<PathBuf>,
) {
    let file_path = find_include_file(path, current_dir, &symtab.include_paths);
    let Some(file_path) = file_path else { return };

    let canon = std::fs::canonicalize(&file_path).unwrap_or_else(|_| file_path.clone());
    if !visited.insert(canon) {
        return;
    }

    let src = match std::fs::read_to_string(&file_path) {
        Ok(s) => s,
        Err(_) => return,
    };

    let tokens = match Lexer::new(&src, path).tokenize() {
        Ok(t) => t,
        Err(_) => return,
    };

    let parsed = match Parser::new(tokens, path).parse_file() {
        Ok(f) => f,
        Err(_) => return,
    };

    // Recursively process transitive includes before extracting declarations
    // from this file so constants and types from dependencies are available.
    let parent_dir = file_path.parent();
    for inc in &parsed.includes {
        process_include(&inc.path, parent_dir, symtab, visited);
    }

    // Extract module declarations from the .m file
    for decl in &parsed.decls {
        match decl {
            Decl::Module(md) => register_module_decl(md, symtab),
            Decl::Var(v) => {
                for name in &v.names {
                    let ty = resolve_ast_type(v.ty.as_ref(), symtab);
                    symtab.define(name, Symbol::Var { ty });
                }
            }
            Decl::Const(c) => {
                if let Some(value) = eval_const_expr(&c.value, 0, &HashMap::new(), symtab) {
                    symtab.define(
                        &c.name,
                        Symbol::Const {
                            ty: ResolvedType::Int,
                            value,
                        },
                    );
                }
            }
            _ => {}
        }
    }
}

/// Record everything one `Mod: module { ... }` declaration contributes: its
/// members (for qualified and imported lookups), the interface name itself,
/// and the ADT declarations code generation needs the field layouts of.
fn register_module_decl(md: &ModuleDecl, symtab: &mut SymbolTable) {
    let members = extract_module_members(&md.members, symtab);
    symtab.register_module(&md.name, members.clone());
    symtab.register_module_adts(&md.name, extract_module_adts(&md.members));
    symtab.register_module_funcs(&md.name, extract_module_funcs(&md.members));
    symtab.register_module_type_aliases(&md.name, extract_module_type_aliases(&md.members));
    symtab.define(
        &md.name,
        Symbol::Module {
            name: md.name.clone(),
            members,
        },
    );
}

/// The ADT declarations an interface makes, by name.
fn extract_module_adts(members: &[ModuleMember]) -> HashMap<String, AdtDecl> {
    members
        .iter()
        .filter_map(|m| match m {
            ModuleMember::Adt(adt) => Some((adt.name.clone(), adt.clone())),
            _ => None,
        })
        .collect()
}

/// The function signatures an interface declares, by name.
fn extract_module_funcs(members: &[ModuleMember]) -> HashMap<String, FuncSig> {
    members
        .iter()
        .filter_map(|m| match m {
            ModuleMember::Func(sig) => Some((sig.name.clone(), sig.clone())),
            _ => None,
        })
        .collect()
}

/// The type aliases an interface declares, by name.
fn extract_module_type_aliases(members: &[ModuleMember]) -> HashMap<String, Type> {
    members
        .iter()
        .filter_map(|m| match m {
            ModuleMember::TypeAlias(ta) => Some((ta.name.clone(), ta.ty.clone())),
            _ => None,
        })
        .collect()
}

fn find_include_file(
    path: &str,
    current_dir: Option<&Path>,
    search_paths: &[String],
) -> Option<PathBuf> {
    if let Some(dir) = current_dir {
        let full = dir.join(path);
        if full.exists() {
            return Some(full);
        }
    }
    // Try relative to search paths
    for dir in search_paths {
        let full = Path::new(dir).join(path);
        if full.exists() {
            return Some(full);
        }
    }
    // Try relative to current directory
    let p = Path::new(path);
    if p.exists() {
        return Some(p.to_path_buf());
    }
    None
}

fn extract_module_members(
    members: &[ModuleMember],
    symtab: &SymbolTable,
) -> HashMap<String, Symbol> {
    let mut map = HashMap::new();
    // `iota` counts up within one `con` declaration and restarts at the next,
    // so `Next, Down, Skip, Quit: con iota;` yields 0,1,2,3 — not four zeroes.
    // Earlier constants of the same interface are visible to later ones.
    let mut iota = IotaCounter::default();
    let mut prior: HashMap<String, ConstValue> = HashMap::new();
    for member in members {
        match member {
            ModuleMember::Const(c) => {
                // A constant this evaluator cannot fold — an ADT- or
                // tuple-valued `con`, say — stays in the interface as an
                // opaque member. That keeps `import` able to see the name
                // while a use site still refuses to invent a value for it.
                let Some(value) = eval_const_expr(&c.value, iota.next(c.span), &prior, symtab)
                else {
                    map.insert(
                        c.name.clone(),
                        Symbol::Opaque {
                            reason: "its value is not a form this compiler can represent yet"
                                .to_string(),
                        },
                    );
                    continue;
                };
                prior.insert(c.name.clone(), value.clone());
                map.insert(
                    c.name.clone(),
                    Symbol::Const {
                        ty: match &value {
                            ConstValue::Real(_) => ResolvedType::Real,
                            ConstValue::String(_) => ResolvedType::String,
                            ConstValue::Int(_) => ResolvedType::Int,
                        },
                        value,
                    },
                );
            }
            ModuleMember::Func(sig) => {
                let params: Vec<(String, ResolvedType)> = sig
                    .params
                    .iter()
                    .flat_map(|p| p.names.iter().map(|n| (n.clone(), resolve_param_type(p))))
                    .collect();
                let ret = sig
                    .ret
                    .as_ref()
                    .map(|t| Box::new(resolve_ast_type_simple(t)));
                map.insert(
                    sig.name.clone(),
                    Symbol::Func {
                        ty: FnType { params, ret },
                    },
                );
            }
            ModuleMember::Var(v) => {
                let ty =
                    resolve_ast_type_simple(v.ty.as_ref().unwrap_or(&Type::Basic(BasicType::Int)));
                for name in &v.names {
                    map.insert(name.clone(), Symbol::Var { ty: ty.clone() });
                }
            }
            ModuleMember::TypeAlias(ta) => {
                let resolved = resolve_ast_type_simple(&ta.ty);
                map.insert(ta.name.clone(), Symbol::Type { resolved });
            }
            ModuleMember::Adt(adt) => {
                map.insert(
                    adt.name.clone(),
                    Symbol::Type {
                        resolved: ResolvedType::Adt(adt.name.clone()),
                    },
                );
            }
            ModuleMember::Exception(exc) => {
                map.insert(
                    exc.name.clone(),
                    Symbol::Const {
                        ty: ResolvedType::String,
                        value: ConstValue::String(exc.name.clone()),
                    },
                );
            }
        }
    }
    map
}

fn resolve_param_type(param: &Param) -> ResolvedType {
    resolve_ast_type_simple(&param.ty)
}

/// Resolve an AST type to a ResolvedType (simple version, no symtab lookup).
fn resolve_ast_type_simple(ty: &Type) -> ResolvedType {
    match ty {
        Type::Basic(BasicType::Int) => ResolvedType::Int,
        Type::Basic(BasicType::Byte) => ResolvedType::Byte,
        Type::Basic(BasicType::Big) => ResolvedType::Big,
        Type::Basic(BasicType::Real) => ResolvedType::Real,
        Type::Basic(BasicType::String) => ResolvedType::String,
        Type::Array(elem) => ResolvedType::Array(Box::new(resolve_ast_type_simple(elem))),
        Type::List(elem) => ResolvedType::List(Box::new(resolve_ast_type_simple(elem))),
        Type::Chan(elem) => ResolvedType::Chan(Box::new(resolve_ast_type_simple(elem))),
        Type::Ref(inner) => ResolvedType::Ref(Box::new(resolve_ast_type_simple(inner))),
        Type::Tuple(types) => {
            ResolvedType::Tuple(types.iter().map(resolve_ast_type_simple).collect())
        }
        Type::Named(qn) => {
            if let Some(qualifier) = &qn.qualifier {
                ResolvedType::Adt(format!("{qualifier}.{}", qn.name))
            } else {
                ResolvedType::Adt(qn.name.clone())
            }
        }
        Type::Func(sig) => {
            let params: Vec<(String, ResolvedType)> = sig
                .params
                .iter()
                .flat_map(|p| p.names.iter().map(|n| (n.clone(), resolve_param_type(p))))
                .collect();
            let ret = sig
                .ret
                .as_ref()
                .map(|t| Box::new(resolve_ast_type_simple(t)));
            ResolvedType::Fn(FnType { params, ret })
        }
        Type::Module(_) => ResolvedType::Module("module".to_string()),
        _ => ResolvedType::Unknown,
    }
}

/// Resolve an AST type with symtab lookup.
fn resolve_ast_type(ty: Option<&Type>, symtab: &SymbolTable) -> ResolvedType {
    match ty {
        Some(t) => {
            // Try to resolve named types via symtab
            if let Type::Named(qn) = t
                && qn.qualifier.is_none()
            {
                if let Some(Symbol::Type { resolved }) = symtab.lookup(&qn.name) {
                    return resolved.clone();
                }
                if let Some(Symbol::Module { .. }) = symtab.lookup(&qn.name) {
                    return ResolvedType::Module(qn.name.clone());
                }
            }
            resolve_ast_type_simple(t)
        }
        None => ResolvedType::Unknown,
    }
}

/// Evaluate a module-interface constant expression.
///
/// `iota` supplies the value of the `iota` keyword for the declaration being
/// folded and `prior` holds the constants already declared in the same
/// interface, which a later one may refer to. Returns `None` when the
/// expression is not a compile-time constant — the caller then leaves the name
/// out of the interface rather than inventing a value for it.
fn eval_const_expr(
    expr: &Expr,
    iota: i64,
    prior: &HashMap<String, ConstValue>,
    symtab: &SymbolTable,
) -> Option<ConstValue> {
    let folded = fold(expr, iota, prior, symtab)?;
    Some(ConstValue::from(&folded))
}

fn fold(
    expr: &Expr,
    iota: i64,
    prior: &HashMap<String, ConstValue>,
    symtab: &SymbolTable,
) -> Option<ConstVal> {
    match expr {
        Expr::IntLit(v, _) => Some(ConstVal::Int(*v)),
        Expr::CharLit(v, _) => Some(ConstVal::Int(*v as i64)),
        Expr::RealLit(v, _) => Some(ConstVal::Real(*v)),
        Expr::StringLit(s, _) => Some(ConstVal::Str(s.clone())),
        Expr::Ident(name, _) if name == "iota" => Some(ConstVal::Int(iota)),
        Expr::Ident(name, _) => prior.get(name).map(ConstVal::from),
        // One interface may define a constant in terms of another's:
        // `bufio.m` has `OREAD: con Sys->OREAD;`. Leaving it unfolded made
        // every `bufio->OREAD` use site unusable.
        Expr::ModQual(module, member, _) => {
            let Expr::Ident(module, _) = module.as_ref() else {
                return None;
            };
            match symtab.lookup_qualified(module, member) {
                Some(Symbol::Const { value, .. }) => Some(ConstVal::from(value)),
                _ => None,
            }
        }
        Expr::Unary(op, inner, _) => match (op, fold(inner, iota, prior, symtab)?) {
            (UnaryOp::Neg, ConstVal::Int(v)) => Some(ConstVal::Int(-v)),
            (UnaryOp::Neg, ConstVal::Real(v)) => Some(ConstVal::Real(-v)),
            (UnaryOp::BitNot, ConstVal::Int(v)) => Some(ConstVal::Int(!v)),
            (UnaryOp::Not, ConstVal::Int(v)) => Some(ConstVal::Int((v == 0) as i64)),
            _ => None,
        },
        Expr::Binary(lhs, op, rhs, _) => {
            let l = fold(lhs, iota, prior, symtab)?;
            let r = fold(rhs, iota, prior, symtab)?;
            fold_const_binary(&l, *op, &r).ok()
        }
        Expr::Cast(ty, inner, _) => match (ty.as_ref(), fold(inner, iota, prior, symtab)?) {
            (Type::Basic(BasicType::Real), ConstVal::Int(v)) => Some(ConstVal::Real(v as f64)),
            (Type::Basic(BasicType::Int | BasicType::Big | BasicType::Byte), ConstVal::Real(v)) => {
                Some(ConstVal::Int(v as i64))
            }
            (Type::Basic(BasicType::String), ConstVal::Int(v)) => {
                Some(ConstVal::Str(v.to_string()))
            }
            (_, v) => Some(v),
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::Span;

    #[test]
    fn eval_const_int() {
        let expr = Expr::IntLit(42, Span::default());
        assert!(matches!(
            eval_const_expr(&expr, 0, &HashMap::new(), &SymbolTable::new()),
            Some(ConstValue::Int(42))
        ));
    }

    #[test]
    fn eval_const_add() {
        let expr = Expr::Binary(
            Box::new(Expr::IntLit(10, Span::default())),
            BinOp::Add,
            Box::new(Expr::IntLit(32, Span::default())),
            Span::default(),
        );
        assert!(matches!(
            eval_const_expr(&expr, 0, &HashMap::new(), &SymbolTable::new()),
            Some(ConstValue::Int(42))
        ));
    }

    #[test]
    fn eval_const_shift() {
        let expr = Expr::Binary(
            Box::new(Expr::IntLit(1, Span::default())),
            BinOp::Lshift,
            Box::new(Expr::IntLit(8, Span::default())),
            Span::default(),
        );
        assert!(matches!(
            eval_const_expr(&expr, 0, &HashMap::new(), &SymbolTable::new()),
            Some(ConstValue::Int(256))
        ));
    }

    #[test]
    fn eval_const_neg() {
        let expr = Expr::Unary(
            UnaryOp::Neg,
            Box::new(Expr::IntLit(7, Span::default())),
            Span::default(),
        );
        assert!(matches!(
            eval_const_expr(&expr, 0, &HashMap::new(), &SymbolTable::new()),
            Some(ConstValue::Int(-7))
        ));
    }

    #[test]
    fn eval_const_string() {
        let expr = Expr::StringLit("hello".to_string(), Span::default());
        assert!(
            matches!(eval_const_expr(&expr, 0, &HashMap::new(), &SymbolTable::new()), Some(ConstValue::String(s)) if s == "hello")
        );
    }

    #[test]
    fn process_includes_extracts_module_decl() {
        let src = r#"implement Test;
Test: module {
    PATH: con "$Test";
    init: fn(nil: ref Draw->Context, nil: list of string);
};
"#;
        let tokens = Lexer::new(src, "<test>")
            .tokenize()
            .ok()
            .unwrap_or_default();
        let file = crate::parser::Parser::new(tokens, "<test>")
            .parse_file()
            .ok()
            .unwrap_or_else(|| SourceFile {
                implement: vec![],
                includes: vec![],
                decls: vec![],
            });
        let mut symtab = SymbolTable::new();
        process_includes(&file, &mut symtab);
        assert!(symtab.lookup("Test").is_some());
    }

    fn members_of(src: &str, module: &str) -> HashMap<String, Symbol> {
        let tokens = Lexer::new(src, "<test>").tokenize().expect("lex");
        let file = crate::parser::Parser::new(tokens, "<test>")
            .parse_file()
            .expect("parse");
        let mut symtab = SymbolTable::new();
        process_includes(&file, &mut symtab);
        symtab.modules.get(module).cloned().unwrap_or_default()
    }

    /// `A, B, C: con iota;` in an interface numbers its names 0,1,2. The
    /// previous evaluator answered 0 for every one of them, so an importer of
    /// `Next, Down, Skip, Quit` silently got four zeroes.
    #[test]
    fn interface_iota_constants_are_numbered() {
        let members = members_of(
            r#"implement Test;
Fs: module {
    Next, Down, Skip, Quit: con iota;
    Big: con Quit + 10;
};
"#,
            "Fs",
        );
        let value = |name: &str| match members.get(name) {
            Some(Symbol::Const {
                value: ConstValue::Int(v),
                ..
            }) => *v,
            other => panic!("{name} should be an int constant, got {other:?}"),
        };
        assert_eq!(
            [
                value("Next"),
                value("Down"),
                value("Skip"),
                value("Quit"),
                value("Big")
            ],
            [0, 1, 2, 3, 13]
        );
    }

    /// A constant whose value this compiler cannot represent stays in the
    /// interface as an opaque member, so `import` can still see the name.
    #[test]
    fn unrepresentable_interface_constant_is_opaque_not_missing() {
        let members = members_of(
            r#"implement Test;
Fs: module {
    Nilentry: con (nil, nil, 0);
};
"#,
            "Fs",
        );
        assert!(matches!(
            members.get("Nilentry"),
            Some(Symbol::Opaque { .. })
        ));
    }

    #[test]
    fn recursive_includes_resolve_and_guard_against_cycles() {
        let dir = std::env::temp_dir().join(format!("ricevm_inc_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        std::fs::write(
            dir.join("a.m"),
            "include \"b.m\";\nModA: module {\n    VAL: con ModB->B_VAL + 1;\n};\n",
        )
        .expect("write a.m");
        std::fs::write(
            dir.join("b.m"),
            "include \"a.m\";\nModB: module {\n    B_VAL: con 41;\n};\n",
        )
        .expect("write b.m");

        let src = "implement T;\ninclude \"a.m\";\nT: module { init: fn(); };\n";
        let tokens = Lexer::new(src, "<test>").tokenize().expect("lex");
        let file = crate::parser::Parser::new(tokens, "<test>")
            .parse_file()
            .expect("parse");
        let mut symtab = SymbolTable::new();
        symtab.add_include_path(dir.to_str().expect("utf8 path"));
        process_includes(&file, &mut symtab);

        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            matches!(
                symtab.lookup_qualified("ModB", "B_VAL"),
                Some(Symbol::Const {
                    value: ConstValue::Int(41),
                    ..
                })
            ),
            "ModB from transitive include should be in symtab"
        );
        assert!(
            matches!(
                symtab.lookup_qualified("ModA", "VAL"),
                Some(Symbol::Const {
                    value: ConstValue::Int(42),
                    ..
                })
            ),
            "ModA->VAL should fold using ModB->B_VAL"
        );
    }

    #[test]
    fn register_module_populates_func_sigs_and_type_aliases() {
        let src = r#"implement Test;
Test: module {
    Cmd: type Node;
    Node: adt { x: int; };
    open: fn(path: string): ref Node;
};
"#;
        let tokens = Lexer::new(src, "<test>").tokenize().expect("lex");
        let file = crate::parser::Parser::new(tokens, "<test>")
            .parse_file()
            .expect("parse");
        let mut symtab = SymbolTable::new();
        process_includes(&file, &mut symtab);

        assert!(
            symtab
                .func_sigs
                .get("Test")
                .and_then(|m| m.get("open"))
                .is_some(),
            "func_sigs should contain Test::open"
        );
        assert!(
            matches!(
                symtab
                    .type_aliases
                    .get("Test")
                    .and_then(|m| m.get("Cmd")),
                Some(Type::Named(qn)) if qn.name == "Node"
            ),
            "type_aliases should contain Cmd -> Node"
        );
    }
}
