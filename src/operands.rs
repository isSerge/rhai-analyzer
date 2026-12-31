//! Generic operand extraction over a compiled [`rhai::AST`].
//!
//! Purely syntactic facts: direct variable paths against literal operands in
//! comparisons, membership tests against literal arrays, and unary calls with
//! literal arguments. No type lattice, inference, or domain knowledge —
//! aliases, indexes, dynamic expressions, and namespace-qualified accesses
//! are conservatively skipped.

use rhai::{AST, ASTNode, BinaryExpr, Dynamic, Expr, FnCallExpr, ImmutableString, Stmt};

/// A literal operand extracted from the AST.
#[derive(Debug, Clone, PartialEq)]
pub enum LiteralValue {
    /// A string literal.
    String(String),
    /// An integer literal ([`rhai::INT`]).
    Integer(rhai::INT),
    /// A float literal ([`rhai::FLOAT`]).
    Float(rhai::FLOAT),
}

/// Which side of a comparison the variable path is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperandSide {
    /// The path is the left operand.
    Left,
    /// The path is the right operand.
    Right,
}

/// A comparison between a direct variable path and a literal, normalized to
/// one fact regardless of the order the operands were written in.
#[derive(Debug, Clone, PartialEq)]
pub struct LiteralComparison {
    /// Operator as written (`==`, `!=`, `<`, `<=`, `>`, `>=`).
    pub operator: String,
    /// The direct variable path (`tx.from`, `log.params.value`).
    pub path: String,
    /// The literal operand.
    pub literal: LiteralValue,
    /// Which side of the comparison the path is on.
    pub path_side: OperandSide,
}

/// A direct variable path tested for membership against a literal array.
///
/// Literal elements are collected even when the array mixes in dynamic
/// elements; `literals` is empty when the array literal has no
/// string/integer/float elements.
#[derive(Debug, Clone, PartialEq)]
pub struct LiteralMembership {
    /// The direct variable path of the tested item.
    pub path: String,
    /// Literal elements of the array, in source order.
    pub literals: Vec<LiteralValue>,
}

/// A unary named-function call with a direct literal argument
/// (e.g. `address("0x...")`). Operator applications (`!`, unary `-`) are not
/// named calls and never produce this fact.
#[derive(Debug, Clone, PartialEq)]
pub struct LiteralCall {
    /// Called function name.
    pub name: String,
    /// The literal argument.
    pub argument: LiteralValue,
}

/// Operand facts extracted from a script.
#[derive(Debug, Default)]
pub struct OperandAnalysis {
    /// Path-vs-literal comparisons, in source order.
    pub comparisons: Vec<LiteralComparison>,
    /// Membership tests against literal arrays, in source order.
    pub memberships: Vec<LiteralMembership>,
    /// Unary calls with literal arguments, in source order.
    pub calls: Vec<LiteralCall>,
}

/// Extracts syntactic operand facts from a compiled [`AST`].
pub fn analyze_operands(ast: &AST) -> OperandAnalysis {
    let mut analysis = OperandAnalysis::default();

    ast.walk(&mut |nodes: &[ASTNode]| {
        match nodes.last().unwrap() {
            // A bare call compiles as `Stmt::FnCall`, not `Stmt::Expr`, so
            // statement-level calls are matched too.
            ASTNode::Stmt(Stmt::FnCall(call, _)) => visit_fn_call(call, &mut analysis),
            ASTNode::Expr(Expr::FnCall(call, _)) => visit_fn_call(call, &mut analysis),
            // `collection.contains(item)` compiles as `Expr::Dot` whose rhs
            // is the `Expr::MethodCall`; the collection is the Dot's lhs,
            // not a call argument.
            ASTNode::Expr(Expr::Dot(bin, _, _)) => visit_dot(bin, &mut analysis),
            _ => {}
        }
        true
    });

    analysis
}

/// Classifies one function-call node into a comparison, membership, or
/// unary-literal-call fact. Each syntactic occurrence is recorded once.
fn visit_fn_call(call: &FnCallExpr, analysis: &mut OperandAnalysis) {
    // Namespace-qualified calls (`mymod::address(...)`) are skipped.
    if !call.namespace.is_empty() {
        return;
    }
    match call.name.as_str() {
        "==" | "!=" | "<" | "<=" | ">" | ">=" if call.args.len() == 2 => {
            if let Some(fact) = comparison_fact(call.name.as_str(), &call.args[0], &call.args[1]) {
                analysis.comparisons.push(fact);
            }
        }
        // `x in arr` compiles to contains(arr, x) with the operands swapped
        // by the parser; plain contains(arr, x) has the same shape.
        "contains" if call.args.len() == 2 => {
            if let Some(fact) = membership_fact(&call.args[0], &call.args[1]) {
                analysis.memberships.push(fact);
            }
        }
        // Operator-token calls (`!`, unary `-`) are not named calls.
        _ if call.args.len() == 1 && call.op_token.is_none() => {
            if let Some(literal) = literal_of(&call.args[0]) {
                analysis.calls.push(LiteralCall {
                    name: call.name.to_string(),
                    argument: literal,
                });
            }
        }
        _ => {}
    }
}

/// Checks a [`Expr::Dot`] node for a `collection.contains(item)` method
/// call. Handled only at the Dot level so the fact is recorded once — the
/// MethodCall node itself does not carry the collection operand.
fn visit_dot(bin: &BinaryExpr, analysis: &mut OperandAnalysis) {
    let Expr::MethodCall(call, _) = &bin.rhs else {
        return;
    };
    if call.namespace.is_empty()
        && call.name == "contains"
        && call.args.len() == 1
        && let Some(fact) = membership_fact(&bin.lhs, &call.args[0])
    {
        analysis.memberships.push(fact);
    }
}

/// Normalizes one comparison call into a [`LiteralComparison`]: exactly one
/// side must be a direct variable path and the other a literal, in either
/// order. The operator is preserved as written.
fn comparison_fact(operator: &str, lhs: &Expr, rhs: &Expr) -> Option<LiteralComparison> {
    if let (Some(path), Some(literal)) = (variable_path(lhs), literal_of(rhs)) {
        return Some(LiteralComparison {
            operator: operator.to_string(),
            path,
            literal,
            path_side: OperandSide::Left,
        });
    }
    if let (Some(path), Some(literal)) = (variable_path(rhs), literal_of(lhs)) {
        return Some(LiteralComparison {
            operator: operator.to_string(),
            path,
            literal,
            path_side: OperandSide::Right,
        });
    }
    None
}

/// Builds a [`LiteralMembership`] when `item` is a direct variable path and
/// `collection` is a literal array. Non-literal collections (aliases,
/// dynamic arrays) produce no fact.
fn membership_fact(collection: &Expr, item: &Expr) -> Option<LiteralMembership> {
    let path = variable_path(item)?;
    let literals = match collection {
        // The optimizer folds all-constant arrays into DynamicConstant.
        Expr::DynamicConstant(value, _) => {
            let elements = value.as_array_ref().ok()?;
            elements.iter().filter_map(literal_of_dynamic).collect()
        }
        Expr::Array(elements, _) => elements.iter().filter_map(literal_of).collect(),
        _ => return None,
    };
    Some(LiteralMembership { path, literals })
}

/// Classifies a literal expression into a [`LiteralValue`]; bool, char, and
/// other constant shapes are not part of the fact family.
fn literal_of(expr: &Expr) -> Option<LiteralValue> {
    match expr {
        Expr::StringConstant(value, _) => Some(LiteralValue::String(value.to_string())),
        Expr::IntegerConstant(value, _) => Some(LiteralValue::Integer(*value)),
        Expr::FloatConstant(value, _) => Some(LiteralValue::Float(**value)),
        _ => None,
    }
}

/// Same classification for an element of an optimizer-folded
/// [`Expr::DynamicConstant`] array.
fn literal_of_dynamic(value: &Dynamic) -> Option<LiteralValue> {
    if value.is_string() {
        Some(LiteralValue::String(
            value.clone_cast::<ImmutableString>().to_string(),
        ))
    } else if value.is_int() {
        Some(LiteralValue::Integer(value.clone_cast()))
    } else if value.is_float() {
        Some(LiteralValue::Float(value.clone_cast()))
    } else {
        None
    }
}

/// Reconstructs a direct dotted variable path (`tx.from`,
/// `log.params.value`). Both parser fold shapes are handled by recursing
/// into `Dot` on either side. Anything dynamic — indexes, method calls
/// mid-chain, namespace-qualified variables, `this` — yields `None` so it is
/// conservatively skipped.
fn variable_path(expr: &Expr) -> Option<String> {
    fn collect(expr: &Expr, parts: &mut Vec<String>) -> Option<()> {
        match expr {
            Expr::Variable(var, _, _) if var.2.is_empty() => parts.push(var.1.to_string()),
            Expr::Property(prop, _) => parts.push(prop.2.to_string()),
            Expr::Dot(bin, _, _) => {
                collect(&bin.lhs, parts)?;
                collect(&bin.rhs, parts)?;
            }
            _ => return None,
        }
        Some(())
    }

    let mut parts = Vec::new();
    collect(expr, &mut parts)?;
    Some(parts.join("."))
}

#[cfg(test)]
mod tests {
    use rhai::{Engine, ParseError};

    use super::*;

    fn analyze_script(script: &str) -> Result<OperandAnalysis, ParseError> {
        let ast = Engine::new().compile(script)?;
        Ok(analyze_operands(&ast))
    }

    // -------------------------------------------------------------------
    // Comparisons
    // -------------------------------------------------------------------

    #[test]
    fn comparison_all_operators_statement_form() {
        let result = analyze_script("a == 1; a != 2; a < 3; a <= 4; a > 5; a >= 6;").unwrap();
        let facts: Vec<_> = result
            .comparisons
            .iter()
            .map(|f| (f.operator.as_str(), f.path_side))
            .collect();
        assert_eq!(
            facts,
            [
                ("==", OperandSide::Left),
                ("!=", OperandSide::Left),
                ("<", OperandSide::Left),
                ("<=", OperandSide::Left),
                (">", OperandSide::Left),
                (">=", OperandSide::Left),
            ]
        );
        let literals: Vec<_> = result
            .comparisons
            .iter()
            .map(|f| f.literal.clone())
            .collect();
        assert_eq!(
            literals,
            [
                LiteralValue::Integer(1),
                LiteralValue::Integer(2),
                LiteralValue::Integer(3),
                LiteralValue::Integer(4),
                LiteralValue::Integer(5),
                LiteralValue::Integer(6),
            ]
        );
    }

    #[test]
    fn comparison_reversed_operand_order() {
        let result = analyze_script(r#"100 > tx.value && "0xdead" != tx.to"#).unwrap();
        assert_eq!(
            result.comparisons,
            vec![
                LiteralComparison {
                    operator: ">".into(),
                    path: "tx.value".into(),
                    literal: LiteralValue::Integer(100),
                    path_side: OperandSide::Right,
                },
                LiteralComparison {
                    operator: "!=".into(),
                    path: "tx.to".into(),
                    literal: LiteralValue::String("0xdead".into()),
                    path_side: OperandSide::Right,
                },
            ]
        );
    }

    #[test]
    fn comparison_three_segment_path_in_short_circuit_branch() {
        let result = analyze_script(r#"flag || log.params.level_one.user == "admin""#).unwrap();
        assert_eq!(
            result.comparisons,
            vec![LiteralComparison {
                operator: "==".into(),
                path: "log.params.level_one.user".into(),
                literal: LiteralValue::String("admin".into()),
                path_side: OperandSide::Left,
            }]
        );
    }

    #[test]
    fn comparison_skips_dynamic_qualified_and_indexed_operands() {
        let result = analyze_script(
            r#"
                mymod::thing == "x";
                tx.logs[0].name == "Transfer";
                address("0xdead") != tx.from;
                tx.from == tx.to;
            "#,
        )
        .unwrap();
        assert!(result.comparisons.is_empty());
    }

    // -------------------------------------------------------------------
    // Memberships
    // -------------------------------------------------------------------

    #[test]
    fn membership_in_operator_both_array_shapes() {
        // All-constant arrays are optimizer-folded into DynamicConstant;
        // arrays with dynamic elements stay unfolded Expr::Array. Literal
        // elements are kept even in mixed arrays, in source order.
        let result = analyze_script(r#"x in [1.5, "s"] && x in [1, "two", y]"#).unwrap();
        assert_eq!(
            result.memberships,
            vec![
                LiteralMembership {
                    path: "x".into(),
                    literals: vec![LiteralValue::Float(1.5), LiteralValue::String("s".into()),],
                },
                LiteralMembership {
                    path: "x".into(),
                    literals: vec![LiteralValue::Integer(1), LiteralValue::String("two".into()),],
                },
            ]
        );
    }

    #[test]
    fn membership_method_syntax_and_non_literal_collections() {
        let result =
            analyze_script(r#"[1, 2].contains(x) || tx.targets.contains(tx.from) && x in arr"#)
                .unwrap();
        // Only the literal-array method receiver yields a fact; variable
        // collections (aliases) produce none under either syntax.
        assert_eq!(
            result.memberships,
            vec![LiteralMembership {
                path: "x".into(),
                literals: vec![LiteralValue::Integer(1), LiteralValue::Integer(2),],
            }]
        );
    }

    #[test]
    fn membership_array_without_literal_elements_yields_empty_literals() {
        // An array-shaped collection still yields the fact even when no
        // element is classifiable — contrast with non-literal collections,
        // which produce no fact at all.
        let result = analyze_script("x in [y]").unwrap();
        assert_eq!(
            result.memberships,
            vec![LiteralMembership {
                path: "x".into(),
                literals: vec![],
            }]
        );
    }

    // -------------------------------------------------------------------
    // Unary literal calls
    // -------------------------------------------------------------------

    #[test]
    fn literal_calls_collected_in_all_branches() {
        let result = analyze_script(r#"address("0xdead"); flag || parse_bigint("123")"#).unwrap();
        assert_eq!(
            result.calls,
            vec![
                LiteralCall {
                    name: "address".into(),
                    argument: LiteralValue::String("0xdead".into()),
                },
                LiteralCall {
                    name: "parse_bigint".into(),
                    argument: LiteralValue::String("123".into()),
                },
            ]
        );
    }

    #[test]
    fn literal_calls_skip_qualified_operator_and_multi_arg() {
        let result =
            analyze_script(r#"mymod::address("0xdead"); address("0x1", "0x2"); !"x""#).unwrap();
        assert!(result.calls.is_empty());
    }
}
