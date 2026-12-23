//! Precompiled expressions.
//!
//! The AST-walking evaluator resolves column names, function names and window
//! function keys on every row. This module lowers an expression once per query
//! into a small tree that already has those answers baked in, while keeping the
//! original AST for any node whose semantics are not lowered here (subqueries,
//! lazy NULL functions, exotic AST nodes).

use std::collections::HashMap;

use sqlparser::ast::{BinaryOperator, Expr, UnaryOperator, Value as SqlValue, ValueWithSpan};

use crate::error::Error;
use crate::evaluator::{
    EvalContext, ExprId, LikePattern, TriBool, cast_value, compare_predicate, eval_binary,
    eval_expr, eval_sql_value, eval_unary,
};
use crate::functions::{
    CompiledAggregate, FnArgs, eval_compiled_aggregate, function_arg_expr, normalized_name,
    parse_function_args,
};
use crate::value::{Value, values_eq};

/// A compiled expression. Every variant evaluates without re-inspecting names
/// or rebuilding strings, except `Ast`, which falls back to the full evaluator.
#[derive(Debug)]
pub(crate) enum CompiledExpr {
    /// Direct index into the current row.
    Column(usize),
    Literal(Value),
    /// Index into the window value columns appended after the source row.
    Window(usize),
    Binary {
        left: Box<CompiledExpr>,
        op: BinaryOperator,
        right: Box<CompiledExpr>,
    },
    Unary {
        op: UnaryOperator,
        expr: Box<CompiledExpr>,
    },
    IsNull(Box<CompiledExpr>),
    IsNotNull(Box<CompiledExpr>),
    IsTrue(Box<CompiledExpr>),
    IsNotTrue(Box<CompiledExpr>),
    IsFalse(Box<CompiledExpr>),
    IsNotFalse(Box<CompiledExpr>),
    InList {
        expr: Box<CompiledExpr>,
        list: Vec<CompiledExpr>,
        negated: bool,
    },
    Between {
        expr: Box<CompiledExpr>,
        low: Box<CompiledExpr>,
        high: Box<CompiledExpr>,
        negated: bool,
    },
    Like {
        expr: Box<CompiledExpr>,
        pattern: CompiledPattern,
        negated: bool,
        case_insensitive: bool,
        escape: Option<char>,
    },
    Case {
        operand: Option<Box<CompiledExpr>>,
        conditions: Vec<(CompiledExpr, CompiledExpr)>,
        else_result: Option<Box<CompiledExpr>>,
    },
    Cast {
        expr: Box<CompiledExpr>,
        data_type: sqlparser::ast::DataType,
    },
    Function(CompiledFunction),
    Ast(Box<Expr>),
}

#[derive(Debug)]
pub(crate) enum CompiledPattern {
    /// A literal pattern, tokenized once per query.
    Literal(LikePattern),
    Expr(Box<CompiledExpr>),
}

#[derive(Debug)]
pub(crate) struct CompiledFunction {
    pub(crate) name: String,
    pub(crate) args: CompiledArgs,
    pub(crate) aggregate: Option<CompiledAggregate>,
}

#[derive(Debug)]
pub(crate) enum CompiledArgs {
    Star,
    All(Vec<CompiledExpr>),
    Distinct(Vec<CompiledExpr>),
}

/// Everything compilation needs to resolve names ahead of execution.
pub(crate) struct CompileContext<'a> {
    pub(crate) columns: &'a HashMap<String, usize>,
    pub(crate) expr_ids: &'a HashMap<Expr, ExprId>,
    pub(crate) window_columns: &'a HashMap<Expr, usize>,
}

pub(crate) fn compile(expr: &Expr, context: &CompileContext<'_>) -> CompiledExpr {
    let fallback = || CompiledExpr::Ast(Box::new(expr.clone()));
    match expr {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => match resolve_column(expr, context) {
            Some(index) => CompiledExpr::Column(index),
            None => fallback(),
        },
        Expr::Value(ValueWithSpan { value, .. }) => match eval_sql_value(value) {
            Ok(value) => CompiledExpr::Literal(value),
            Err(_) => fallback(),
        },
        Expr::Nested(inner) => compile(inner, context),
        Expr::BinaryOp { left, op, right } => CompiledExpr::Binary {
            left: Box::new(compile(left, context)),
            op: op.clone(),
            right: Box::new(compile(right, context)),
        },
        Expr::UnaryOp { op, expr } => CompiledExpr::Unary {
            op: *op,
            expr: Box::new(compile(expr, context)),
        },
        Expr::IsNull(inner) => CompiledExpr::IsNull(Box::new(compile(inner, context))),
        Expr::IsNotNull(inner) => CompiledExpr::IsNotNull(Box::new(compile(inner, context))),
        Expr::IsTrue(inner) => CompiledExpr::IsTrue(Box::new(compile(inner, context))),
        Expr::IsNotTrue(inner) => CompiledExpr::IsNotTrue(Box::new(compile(inner, context))),
        Expr::IsFalse(inner) => CompiledExpr::IsFalse(Box::new(compile(inner, context))),
        Expr::IsNotFalse(inner) => CompiledExpr::IsNotFalse(Box::new(compile(inner, context))),
        Expr::InList {
            expr,
            list,
            negated,
        } => CompiledExpr::InList {
            expr: Box::new(compile(expr, context)),
            list: list.iter().map(|item| compile(item, context)).collect(),
            negated: *negated,
        },
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => CompiledExpr::Between {
            expr: Box::new(compile(expr, context)),
            low: Box::new(compile(low, context)),
            high: Box::new(compile(high, context)),
            negated: *negated,
        },
        Expr::Like {
            negated,
            expr,
            pattern,
            escape_char,
            ..
        } => compile_like(expr, pattern, escape_char, *negated, false, context),
        Expr::ILike {
            negated,
            expr,
            pattern,
            escape_char,
            ..
        } => compile_like(expr, pattern, escape_char, *negated, true, context),
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => CompiledExpr::Case {
            operand: operand
                .as_ref()
                .map(|operand| Box::new(compile(operand, context))),
            conditions: conditions
                .iter()
                .map(|case| {
                    (
                        compile(&case.condition, context),
                        compile(&case.result, context),
                    )
                })
                .collect(),
            else_result: else_result
                .as_ref()
                .map(|result| Box::new(compile(result, context))),
        },
        Expr::Cast {
            expr, data_type, ..
        } => CompiledExpr::Cast {
            expr: Box::new(compile(expr, context)),
            data_type: data_type.clone(),
        },
        Expr::Function(func) => compile_function(expr, func, context),
        _ => fallback(),
    }
}

/// Mirror the runtime column resolution in `resolve_column` /
/// `resolve_compound_column`: an unambiguous bare name wins, then the joined
/// lowercase qualifier. Anything unresolved keeps the AST so runtime errors
/// (and outer-scope lookups) behave exactly as before.
fn resolve_column(expr: &Expr, context: &CompileContext<'_>) -> Option<usize> {
    let parts: Vec<&str> = match expr {
        Expr::Identifier(ident) => vec![ident.value.as_str()],
        Expr::CompoundIdentifier(parts) => parts.iter().map(|part| part.value.as_str()).collect(),
        _ => return None,
    };
    if let Some(last) = parts.last() {
        if let Some(index) = context.columns.get(*last)
            && *index != usize::MAX
        {
            return Some(*index);
        }
        let lowered = last.to_lowercase();
        if lowered != *last
            && let Some(index) = context.columns.get(&lowered)
            && *index != usize::MAX
        {
            return Some(*index);
        }
    }
    if parts.len() >= 2 {
        let joined = parts
            .iter()
            .map(|part| part.to_lowercase())
            .collect::<Vec<_>>()
            .join(".");
        if let Some(index) = context.columns.get(&joined)
            && *index != usize::MAX
        {
            return Some(*index);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn compile_like(
    expr: &Expr,
    pattern: &Expr,
    escape_char: &Option<ValueWithSpan>,
    negated: bool,
    case_insensitive: bool,
    context: &CompileContext<'_>,
) -> CompiledExpr {
    let escape = escape_char.as_ref().and_then(|escape| match &escape.value {
        SqlValue::SingleQuotedString(text) | SqlValue::DoubleQuotedString(text) => {
            text.chars().next()
        }
        _ => None,
    });
    let pattern = match pattern {
        Expr::Value(ValueWithSpan {
            value: SqlValue::SingleQuotedString(text) | SqlValue::DoubleQuotedString(text),
            ..
        }) => CompiledPattern::Literal(LikePattern::new(text, escape)),
        _ => CompiledPattern::Expr(Box::new(compile(pattern, context))),
    };
    CompiledExpr::Like {
        expr: Box::new(compile(expr, context)),
        pattern,
        negated,
        case_insensitive,
        escape,
    }
}

fn compile_function(
    expr: &Expr,
    func: &sqlparser::ast::Function,
    context: &CompileContext<'_>,
) -> CompiledExpr {
    let fallback = || CompiledExpr::Ast(Box::new(expr.clone()));
    let name = normalized_name(&func.name);
    if func.over.is_some() {
        // Window calls are precomputed per row; reference them by column
        // index instead of cloning and hashing the whole function AST.
        return match context.window_columns.get(expr) {
            Some(index) => CompiledExpr::Window(*index),
            None => fallback(),
        };
    }
    let Ok(args) = parse_function_args(&func.args) else {
        return fallback();
    };
    if crate::functions::AGGREGATE_FUNCTIONS.contains(&name.as_ref()) {
        return compile_aggregate(expr, &name, &args, context);
    }
    if matches!(name.as_ref(), "ifnull" | "coalesce") {
        // These evaluate their arguments lazily; keep the AST path so
        // `COALESCE(1, 1/0)` does not evaluate the dead branch.
        return fallback();
    }
    match compile_args(&args, context) {
        Some(args) => CompiledExpr::Function(CompiledFunction {
            name: name.into_owned(),
            args,
            aggregate: None,
        }),
        None => fallback(),
    }
}

fn compile_aggregate(
    expr: &Expr,
    name: &str,
    args: &FnArgs<'_>,
    context: &CompileContext<'_>,
) -> CompiledExpr {
    let fallback = || CompiledExpr::Ast(Box::new(expr.clone()));
    let distinct = matches!(args, FnArgs::Distinct(_));
    let star = matches!(args, FnArgs::Star);
    // COUNT(*) counts rows; other aggregates reject a wildcard. Keep those
    // error paths on the AST evaluator.
    if star {
        return if name == "count" {
            CompiledExpr::Function(CompiledFunction {
                name: name.to_string(),
                args: CompiledArgs::Star,
                aggregate: Some(CompiledAggregate {
                    argument_id: None,
                    argument: None,
                    distinct: false,
                    star: true,
                }),
            })
        } else {
            fallback()
        };
    }
    let count = match args {
        FnArgs::Star => 0,
        FnArgs::All(list) | FnArgs::Distinct(list) => list.len(),
    };
    let Some(argument_expr) = args.first_expr() else {
        return fallback();
    };
    if count != 1 {
        return fallback();
    }
    let Some(argument_id) = context.expr_ids.get(argument_expr).copied() else {
        return fallback();
    };
    CompiledExpr::Function(CompiledFunction {
        name: name.to_string(),
        args: CompiledArgs::Star,
        aggregate: Some(CompiledAggregate {
            argument_id: Some(argument_id),
            argument: Some(Box::new(compile(argument_expr, context))),
            distinct,
            star: false,
        }),
    })
}

fn compile_args(args: &FnArgs<'_>, context: &CompileContext<'_>) -> Option<CompiledArgs> {
    let compile_list = |list: &[sqlparser::ast::FunctionArg]| {
        list.iter()
            .map(|arg| {
                function_arg_expr(arg)
                    .ok()
                    .map(|expr| compile(expr, context))
            })
            .collect::<Option<Vec<_>>>()
    };
    match args {
        FnArgs::Star => Some(CompiledArgs::Star),
        FnArgs::All(list) => Some(CompiledArgs::All(compile_list(list)?)),
        FnArgs::Distinct(list) => Some(CompiledArgs::Distinct(compile_list(list)?)),
    }
}

pub(crate) fn eval(
    ctx: &EvalContext<'_>,
    compiled: &CompiledExpr,
    current: &[Value],
) -> Result<Value, Error> {
    match compiled {
        CompiledExpr::Column(index) => Ok(current.get(*index).cloned().unwrap_or(Value::Null)),
        CompiledExpr::Literal(value) => Ok(value.clone()),
        CompiledExpr::Window(index) => match ctx.window_base {
            Some(base) => Ok(current.get(base + index).cloned().unwrap_or(Value::Null)),
            None => Err("Window function was not computed for this row"
                .to_string()
                .into()),
        },
        CompiledExpr::Binary { left, op, right } => {
            if matches!(op, BinaryOperator::And | BinaryOperator::Or) {
                let a = TriBool::from_value(&eval(ctx, left, current)?);
                let short_circuited = match op {
                    BinaryOperator::And => a == TriBool::False,
                    BinaryOperator::Or => a == TriBool::True,
                    _ => unreachable!("checked above"),
                };
                if short_circuited {
                    return Ok(Value::Bool(matches!(op, BinaryOperator::Or)));
                }
                let b = TriBool::from_value(&eval(ctx, right, current)?);
                return Ok(match op {
                    BinaryOperator::And => a.and(b),
                    BinaryOperator::Or => a.or(b),
                    _ => unreachable!("checked above"),
                }
                .into_value());
            }
            eval_binary(op, eval(ctx, left, current)?, eval(ctx, right, current)?)
        }
        CompiledExpr::Unary { op, expr } => eval_unary(op, eval(ctx, expr, current)?),
        CompiledExpr::IsNull(inner) => Ok(Value::Bool(eval(ctx, inner, current)?.is_null())),
        CompiledExpr::IsNotNull(inner) => Ok(Value::Bool(!eval(ctx, inner, current)?.is_null())),
        CompiledExpr::IsTrue(inner) => Ok(Value::Bool(eval(ctx, inner, current)?.truthy())),
        CompiledExpr::IsNotTrue(inner) => Ok(Value::Bool(!eval(ctx, inner, current)?.truthy())),
        CompiledExpr::IsFalse(inner) => {
            let value = eval(ctx, inner, current)?;
            Ok(Value::Bool(!value.is_null() && !value.truthy()))
        }
        CompiledExpr::IsNotFalse(inner) => {
            let value = eval(ctx, inner, current)?;
            Ok(Value::Bool(value.is_null() || value.truthy()))
        }
        CompiledExpr::InList {
            expr,
            list,
            negated,
        } => {
            let value = eval(ctx, expr, current)?;
            if value.is_null() {
                return Ok(Value::Null);
            }
            let mut found = false;
            let mut saw_null = false;
            for item in list {
                let item_value = eval(ctx, item, current)?;
                if item_value.is_null() {
                    saw_null = true;
                } else if values_eq(&value, &item_value) {
                    found = true;
                    break;
                }
            }
            Ok(if found {
                Value::Bool(!negated)
            } else if saw_null {
                Value::Null
            } else {
                Value::Bool(*negated)
            })
        }
        CompiledExpr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let value = eval(ctx, expr, current)?;
            let low = eval(ctx, low, current)?;
            let high = eval(ctx, high, current)?;
            let lower = compare_predicate(&value, &low, |ordering| {
                ordering != std::cmp::Ordering::Less
            });
            let upper = compare_predicate(&value, &high, |ordering| {
                ordering != std::cmp::Ordering::Greater
            });
            let result = lower.and(upper);
            Ok(if *negated {
                result.not().into_value()
            } else {
                result.into_value()
            })
        }
        CompiledExpr::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
            escape,
        } => {
            let value = eval(ctx, expr, current)?;
            let matched = match pattern {
                CompiledPattern::Literal(pattern) => {
                    if value.is_null() {
                        return Ok(Value::Null);
                    }
                    pattern.matches(&value.display_text(), *case_insensitive)
                }
                CompiledPattern::Expr(pattern_expr) => {
                    let pattern_value = eval(ctx, pattern_expr, current)?;
                    if value.is_null() || pattern_value.is_null() {
                        return Ok(Value::Null);
                    }
                    crate::evaluator::like_match(
                        &value.display_text(),
                        &pattern_value.display_text(),
                        *case_insensitive,
                        *escape,
                    )
                }
            };
            Ok(Value::Bool(if *negated { !matched } else { matched }))
        }
        CompiledExpr::Case {
            operand,
            conditions,
            else_result,
        } => {
            let operand_value = match operand {
                Some(operand) => Some(eval(ctx, operand, current)?),
                None => None,
            };
            for (condition, result) in conditions {
                let matched = match &operand_value {
                    Some(expected) => values_eq(expected, &eval(ctx, condition, current)?),
                    None => eval(ctx, condition, current)?.truthy(),
                };
                if matched {
                    return eval(ctx, result, current);
                }
            }
            match else_result {
                Some(result) => eval(ctx, result, current),
                None => Ok(Value::Null),
            }
        }
        CompiledExpr::Cast { expr, data_type } => cast_value(eval(ctx, expr, current)?, data_type),
        CompiledExpr::Function(function) => eval_function(ctx, function, current),
        CompiledExpr::Ast(expr) => eval_expr(ctx, expr, current),
    }
}

/// Evaluate a compiled scalar function. Aggregate calls are routed through the
/// shared aggregate cache; everything else uses the same value-level
/// dispatcher as the AST evaluator.
pub(crate) fn eval_function(
    ctx: &EvalContext<'_>,
    function: &CompiledFunction,
    current: &[Value],
) -> Result<Value, Error> {
    if let Some(aggregate) = &function.aggregate {
        return eval_compiled_aggregate(ctx, &function.name, aggregate);
    }
    let values = match &function.args {
        CompiledArgs::Star => return Err("Wildcard is not allowed here".to_string().into()),
        CompiledArgs::All(args) | CompiledArgs::Distinct(args) => args
            .iter()
            .map(|arg| eval(ctx, arg, current))
            .collect::<Result<Vec<_>, _>>()?,
    };
    match crate::functions::eval_scalar_values(&function.name, &values, &ctx.now)? {
        Some(value) => Ok(value),
        None => Err(format!("Unknown function `{}`", function.name).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluator::QueryRuntime;
    use sqlparser::dialect::MySqlDialect;
    use sqlparser::parser::Parser;

    fn parse(sql: &str) -> Expr {
        Parser::new(&MySqlDialect {})
            .try_with_sql(sql)
            .expect("valid expression")
            .parse_expr()
            .expect("valid expression")
    }

    fn context() -> (HashMap<String, usize>, Vec<Value>) {
        let columns = HashMap::from([
            ("id".to_string(), 0),
            ("name".to_string(), 1),
            ("score".to_string(), 2),
            ("missing".to_string(), usize::MAX),
        ]);
        let row = vec![
            Value::Int(2),
            Value::Text("Alice".into()),
            Value::Float(9.5),
        ];
        (columns, row)
    }

    /// The compiled expression must produce exactly the same result as the
    /// AST walker for every supported expression shape.
    fn check(sql: &str) -> Result<Value, String> {
        let expr = parse(sql);
        let (columns, row) = context();
        let runtime = QueryRuntime::default();
        let ctx = EvalContext::new(
            &columns,
            std::slice::from_ref(&row),
            &[],
            chrono::Local::now(),
            &runtime,
        );
        let ids = HashMap::new();
        let windows = HashMap::new();
        let compiled = compile(
            &expr,
            &CompileContext {
                columns: &columns,
                expr_ids: &ids,
                window_columns: &windows,
            },
        );
        let expected = eval_expr(&ctx, &expr, &row).map_err(|error| error.to_string());
        let actual = eval(&ctx, &compiled, &row).map_err(|error| error.to_string());
        assert_eq!(expected, actual, "expression: {sql}");
        expected
    }

    #[test]
    fn compiled_matches_ast_for_core_expressions() {
        assert_eq!(check("id + 1"), Ok(Value::Int(3)));
        assert_eq!(check("score * 2"), Ok(Value::Float(19.0)));
        assert_eq!(check("name = 'Alice'"), Ok(Value::Bool(true)));
        assert_eq!(check("id > 1 AND score < 10"), Ok(Value::Bool(true)));
        assert_eq!(check("id = 1 OR score > 9"), Ok(Value::Bool(true)));
        assert_eq!(check("NOT (id = 1)"), Ok(Value::Bool(true)));
        assert_eq!(check("id IN (1, 2, NULL)"), Ok(Value::Bool(true)));
        assert_eq!(check("id NOT IN (1, 3)"), Ok(Value::Bool(true)));
        assert_eq!(check("score BETWEEN 9 AND 10"), Ok(Value::Bool(true)));
        assert_eq!(check("name LIKE 'A%'"), Ok(Value::Bool(true)));
        assert_eq!(check("name ILIKE 'a%'"), Ok(Value::Bool(true)));
        assert_eq!(
            check("CASE WHEN id > 1 THEN 'big' ELSE 'small' END"),
            Ok(Value::Text("big".into()))
        );
        assert_eq!(
            check("CASE id WHEN 2 THEN 'two' END"),
            Ok(Value::Text("two".into()))
        );
        assert_eq!(check("CAST(id AS TEXT)"), Ok(Value::Text("2".into())));
        assert_eq!(check("LOWER(name)"), Ok(Value::Text("alice".into())));
        assert_eq!(check("id IS NOT NULL"), Ok(Value::Bool(true)));
        assert_eq!(check("id IS TRUE"), Ok(Value::Bool(true)));
    }

    #[test]
    fn compiled_matches_ast_for_nulls_and_errors() {
        assert_eq!(check("NULL + 1"), Ok(Value::Null));
        assert_eq!(check("NULL LIKE '%x'"), Ok(Value::Null));
        assert_eq!(check("id IN (1, NULL)"), Ok(Value::Null));
        // Errors must match text exactly.
        assert!(check("missing").is_err());
        assert!(check("1 / 0").is_err());
        assert!(check("id + 'x'").is_err());
        assert!(check("NOPE(1)").is_err());
    }

    #[test]
    fn compiled_like_uses_literal_fast_path_and_dynamic_patterns() {
        assert_eq!(check("name LIKE 'Al%'"), Ok(Value::Bool(true)));
        assert_eq!(check("name LIKE '%ice'"), Ok(Value::Bool(true)));
        assert_eq!(check("name LIKE '%li%'"), Ok(Value::Bool(true)));
        assert_eq!(check("name LIKE name"), Ok(Value::Bool(true)));
        assert_eq!(check("name LIKE 'A_ice'"), Ok(Value::Bool(true)));
    }

    #[test]
    fn window_calls_compile_to_column_references() {
        let expr = parse("SUM(score) OVER (ORDER BY id)");
        let (columns, _) = context();
        let ids = HashMap::new();
        let windows = HashMap::from([(expr.clone(), 3usize)]);
        let compiled = compile(
            &expr,
            &CompileContext {
                columns: &columns,
                expr_ids: &ids,
                window_columns: &windows,
            },
        );
        assert!(matches!(compiled, CompiledExpr::Window(3)));
    }

    #[test]
    fn aggregate_calls_compile_with_a_planned_argument() {
        let expr = parse("SUM(score)");
        let (columns, _) = context();
        let ids = HashMap::from([(parse("score"), ExprId(0))]);
        let windows = HashMap::new();
        let compiled = compile(
            &expr,
            &CompileContext {
                columns: &columns,
                expr_ids: &ids,
                window_columns: &windows,
            },
        );
        let CompiledExpr::Function(function) = compiled else {
            panic!("expected a compiled function");
        };
        let aggregate = function.aggregate.expect("aggregate metadata");
        assert_eq!(aggregate.argument_id, Some(ExprId(0)));
        assert!(!aggregate.star && !aggregate.distinct);
    }

    #[test]
    fn compiled_short_circuits_like_the_ast() {
        // The right side would be a division-by-zero error if evaluated.
        assert_eq!(check("FALSE AND 1/0 = 1"), Ok(Value::Bool(false)));
        assert_eq!(check("TRUE OR 1/0 = 1"), Ok(Value::Bool(true)));
    }
}
