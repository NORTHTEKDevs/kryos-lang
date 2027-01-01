//! Contract syntax (v1.6 P2): `@requires` / `@ensures` become pure ghost
//! functions, `@invariant` folds into its `while` condition, and the ghost
//! name space is reserved.

use kryos_ast::{BinOp, Decl, Expr, Stmt, CONTRACT_PREFIX};
use kryos_lexer::Lexer;
use kryos_parser::parse;

fn parse_ok(src: &str) -> kryos_ast::Module {
    let tokens = Lexer::new(src, 0).tokenize();
    parse(tokens).unwrap_or_else(|d| panic!("parse failed: {:?}", d))
}

fn parse_codes(src: &str) -> Vec<String> {
    let tokens = Lexer::new(src, 0).tokenize();
    match parse(tokens) {
        Ok(_) => Vec::new(),
        Err(diags) => diags.into_iter().filter_map(|d| d.code).collect(),
    }
}

fn find_fn<'a>(m: &'a kryos_ast::Module, want: &str) -> &'a Decl {
    m.declarations
        .iter()
        .find(|d| matches!(d, Decl::Function { name, .. } if name == want))
        .unwrap_or_else(|| panic!("no fn {want}"))
}

#[test]
fn parses_requires_and_ensures_into_ghosts() {
    let m = parse_ok(
        "@requires(a > 0)\n@requires(b > 0)\n@ensures(result >= a)\nfn f(a: i64, b: i64) -> i64 {\n    return a + b\n}\n",
    );
    for (name, n_params, last) in [
        ("__kryos_contract_req_f_0", 2, "b"),
        ("__kryos_contract_req_f_1", 2, "b"),
        ("__kryos_contract_ens_f_0", 3, "result"),
    ] {
        let Decl::Function { params, ret_ty, annotations, body, .. } = find_fn(&m, name) else {
            unreachable!()
        };
        assert!(name.starts_with(CONTRACT_PREFIX));
        assert_eq!(params.len(), n_params, "{name}");
        assert_eq!(params.last().unwrap().name, last, "{name}");
        assert!(format!("{:?}", ret_ty).contains("bool"), "{name}: {:?}", ret_ty);
        assert!(
            annotations.iter().any(|a| a.name == "capabilities" && a.args.is_empty()),
            "{name} must carry @capabilities()"
        );
        let stmts = &body.as_ref().unwrap().stmts;
        assert!(matches!(stmts.as_slice(), [Stmt::Return { value: Some(_), .. }]));
    }
    let Decl::Function { annotations, .. } = find_fn(&m, "f") else { unreachable!() };
    let contracts: Vec<_> = annotations.iter().filter(|a| a.expr.is_some()).collect();
    assert_eq!(contracts.len(), 3, "f keeps its contract annotations");
}

fn while_invariants(m: &kryos_ast::Module) -> (Vec<Expr>, Expr) {
    let Decl::Function { body, .. } = find_fn(m, "f") else { unreachable!() };
    for s in &body.as_ref().unwrap().stmts {
        if let Stmt::While { invariants, condition, .. } = s {
            return (invariants.clone(), condition.clone());
        }
    }
    panic!("no while");
}

#[test]
fn invariant_attaches_to_while() {
    let m = parse_ok(
        "fn f() {\n    let mut i = 0\n    @invariant(i >= 0)\n    while i < 10 {\n        i = i + 1\n    }\n}\n",
    );
    let (invs, cond) = while_invariants(&m);
    assert_eq!(invs.len(), 1);
    assert!(matches!(invs[0], Expr::BinaryOp { op: BinOp::GtEq, .. }));
    assert!(matches!(cond, Expr::BinaryOp { op: BinOp::Lt, .. }), "condition stays as written");
}

#[test]
fn several_invariants_keep_source_order() {
    let m = parse_ok(
        "fn f() {\n    let mut i = 0\n    @invariant(i >= 0)\n    @invariant(i <= 10)\n    while i < 10 {\n        i = i + 1\n    }\n}\n",
    );
    let (invs, _) = while_invariants(&m);
    assert_eq!(invs.len(), 2);
    assert!(matches!(invs[1], Expr::BinaryOp { op: BinOp::LtEq, .. }));
}

#[test]
fn invariant_not_before_while_is_error() {
    let codes = parse_codes("fn f() {\n    @invariant(true)\n    let x = 1\n}\n");
    assert!(codes.iter().any(|c| c == "E0110"), "{codes:?}");
    let codes = parse_codes(
        "fn f() {\n    @invariant(true)\n    while let Some(x) = g() {\n        break\n    }\n}\n",
    );
    assert!(codes.iter().any(|c| c == "E0110"), "{codes:?}");
}

#[test]
fn contract_on_method_is_error() {
    let codes = parse_codes(
        "struct S {\n    x: i64\n}\nimpl S {\n    @requires(true)\n    fn m(self) -> i64 {\n        return 1\n    }\n}\n",
    );
    assert!(codes.iter().any(|c| c == "E0110"), "impl method: {codes:?}");
    let codes = parse_codes("@ensures(true)\nstruct S {\n    x: i64\n}\n");
    assert!(codes.iter().any(|c| c == "E0110"), "struct: {codes:?}");
    let codes = parse_codes("trait T {\n    @requires(true)\n    fn m(self) -> i64\n}\n");
    assert!(codes.iter().any(|c| c == "E0110"), "trait item: {codes:?}");
}

#[test]
fn ensures_result_clashing_with_param_is_error() {
    let codes = parse_codes("@ensures(result > 0)\nfn f(result: i64) -> i64 {\n    return result\n}\n");
    assert!(codes.iter().any(|c| c == "E0110"), "{codes:?}");
}

#[test]
fn user_contract_prefix_is_reserved() {
    let codes = parse_codes("fn __kryos_contract_x() {\n}\n");
    assert!(codes.iter().any(|c| c == "E0509"), "decl: {codes:?}");
    let codes = parse_codes("fn main() {\n    let b = __kryos_loop_inv(true)\n}\n");
    assert!(codes.iter().any(|c| c == "E0509"), "call: {codes:?}");
}

/// P2 security review A: a name that CONTAINS the ghost prefix or the
/// marker is reserved too, so no real function can pass for a ghost in a
/// report (`x__kryos_contract_y` vanished from `manifest --inferred`).
#[test]
fn ghost_prefix_inside_a_name_is_reserved() {
    let codes = parse_codes("fn x__kryos_contract_y() -> i64 {\n    return 1\n}\n");
    assert!(codes.iter().any(|c| c == "E0509"), "infix: {codes:?}");
    let codes = parse_codes("fn main() {\n    let a__kryos_loop_inv_b = 1\n}\n");
    assert!(codes.iter().any(|c| c == "E0509"), "marker infix: {codes:?}");
    let codes = parse_codes("fn kryos_contract() -> i64 {\n    return 1\n}\n");
    assert!(!codes.iter().any(|c| c == "E0509"), "ordinary name: {codes:?}");
}
