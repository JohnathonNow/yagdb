use nom::{
    branch::alt,
    bytes::complete::{tag, take_while},
    character::complete::{alpha1, alphanumeric1, char, digit1, multispace0},
    combinator::{all_consuming, map, opt, recognize},
    error::Error,
    multi::{many0, many1, separated_list1},
    sequence::{delimited, pair, preceded, tuple},
    IResult,
};
use std::collections::HashMap;

#[derive(Debug, PartialEq, Clone)]
pub struct NodePattern {
    pub variable: Option<String>,
    pub label: Option<String>,
    pub properties: HashMap<String, crate::property::PropertyValue>,
}

#[derive(Debug, PartialEq, Clone)]
pub struct RelPattern {
    pub variable: Option<String>,
    pub label: Option<String>,
    pub properties: HashMap<String, crate::property::PropertyValue>,
    pub length: Option<(usize, Option<usize>)>,
    pub direction: RelDirection,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum RelDirection {
    Outgoing,
    Incoming,
    Undirected,
}

impl RelDirection {
    pub fn reversed(self) -> Self {
        match self {
            Self::Outgoing => Self::Incoming,
            Self::Incoming => Self::Outgoing,
            Self::Undirected => Self::Undirected,
        }
    }

    pub(crate) fn target(self, start: usize, end: usize, node: usize) -> Option<usize> {
        match self {
            Self::Outgoing if start == node => Some(end),
            Self::Incoming if end == node => Some(start),
            Self::Undirected if start == node => Some(end),
            Self::Undirected if end == node => Some(start),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Clone)]
pub enum PathPart {
    Node(NodePattern),
    Edge(RelPattern, NodePattern),
}

#[derive(Debug, PartialEq, Clone)]
pub struct Path {
    pub bound_variable: Option<String>,
    pub start: NodePattern,
    pub edges: Vec<(RelPattern, NodePattern)>,
    pub shortest_path: bool,
}

#[derive(Debug, PartialEq, Clone)]
pub enum MathOp {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
    Power,
}

#[derive(Debug, PartialEq, Clone)]
pub enum Expression {
    Property(String, String),
    StringLiteral(String),
    NumberLiteral(f64),
    BooleanLiteral(bool),
    Variable(String),
    Function(String, Vec<Expression>),
    Parameter(String),
    List(Vec<Expression>),
    Map(std::collections::HashMap<String, Expression>),
    Math(Box<Expression>, MathOp, Box<Expression>),
    None {
        variable: String,
        list: Box<Expression>,
        predicate: Box<Condition>,
    },
}

pub fn format_expr(expr: &Expression) -> String {
    match expr {
        Expression::Property(var, prop) => format!("{}.{}", var, prop),
        Expression::StringLiteral(s) => format!("'{}'", s),
        Expression::NumberLiteral(n) => n.to_string(),
        Expression::BooleanLiteral(b) => b.to_string(),
        Expression::Variable(var) => var.to_string(),
        Expression::Parameter(param) => format!("${}", param),
        Expression::Function(func, args) => {
            let arg_strs: Vec<String> = args.iter().map(format_expr).collect();
            format!("{}({})", func, arg_strs.join(", "))
        }
        Expression::List(elements) => {
            let el_strs: Vec<String> = elements.iter().map(format_expr).collect();
            format!("[{}]", el_strs.join(", "))
        }
        Expression::Map(map) => {
            let mut pairs: Vec<_> = map.iter().collect();
            pairs.sort_by(|a, b| a.0.cmp(b.0));
            let mut formatted_pairs = Vec::new();
            for (k, v) in pairs {
                formatted_pairs.push(format!("{}: {}", k, format_expr(v)));
            }
            format!("{{{}}}", formatted_pairs.join(", "))
        }
        Expression::Math(left, op, right) => {
            let op_str = match op {
                MathOp::Add => "+",
                MathOp::Subtract => "-",
                MathOp::Multiply => "*",
                MathOp::Divide => "/",
                MathOp::Modulo => "%",
                MathOp::Power => "^",
            };
            format!("{} {} {}", format_expr(left), op_str, format_expr(right))
        }
        Expression::None {
            variable,
            list,
            predicate,
        } => format!(
            "none({} IN {} WHERE {})",
            variable,
            format_expr(list),
            format_condition(predicate)
        ),
    }
}

fn format_condition(condition: &Condition) -> String {
    match condition {
        Condition::Boolean(expr) => format_expr(expr),
        Condition::HasLabel { variable, label } => format!("{}:{}", variable, label),
        Condition::And(a, b) => format!("({} AND {})", format_condition(a), format_condition(b)),
        Condition::Or(a, b) => format!("({} OR {})", format_condition(a), format_condition(b)),
        Condition::Not(inner) => format!("NOT ({})", format_condition(inner)),
        Condition::Compare { left, op, right } => {
            let op = match op {
                CompareOp::Eq => "=",
                CompareOp::Neq => "<>",
                CompareOp::Gt => ">",
                CompareOp::Gte => ">=",
                CompareOp::Lt => "<",
                CompareOp::Lte => "<=",
                CompareOp::StartsWith => "STARTS WITH",
                CompareOp::EndsWith => "ENDS WITH",
                CompareOp::Contains => "CONTAINS",
                CompareOp::In => "IN",
                CompareOp::RegexMatch => "=~",
            };
            format!("{} {} {}", format_expr(left), op, format_expr(right))
        }
        Condition::IsNull(expr) => format!("{} IS NULL", format_expr(expr)),
        Condition::IsNotNull(expr) => format!("{} IS NOT NULL", format_expr(expr)),
        Condition::Exists(query) => format!("EXISTS {{ {:?} }}", query),
    }
}

#[derive(Debug, PartialEq, Clone)]
pub enum CompareOp {
    Eq,
    Neq,
    Gt,
    Gte,
    Lt,
    Lte,
    StartsWith,
    EndsWith,
    Contains,
    In,
    RegexMatch,
}

#[derive(Debug, PartialEq, Clone)]
pub enum Condition {
    Boolean(Expression),
    HasLabel {
        variable: String,
        label: String,
    },
    And(Box<Condition>, Box<Condition>),
    Or(Box<Condition>, Box<Condition>),
    Not(Box<Condition>),
    Compare {
        left: Expression,
        op: CompareOp,
        right: Expression,
    },
    IsNull(Expression),
    IsNotNull(Expression),
    Exists(Box<Query>),
}

#[derive(Debug, PartialEq, Clone)]
pub enum ProjectionItem {
    Star,
    Variable(String),
    AliasedVariable(String, String),
    Property(String, String),
    AliasedProperty(String, String, String),
    Aggregate {
        func: String,
        expr: Expression,
        alias: Option<String>,
    },
    Function {
        func: String,
        args: Vec<Expression>,
        alias: Option<String>,
    },
    Expression {
        expr: Expression,
        alias: Option<String>,
    },
}

#[derive(Debug, PartialEq, Clone)]
pub enum RemoveItem {
    Property(String, String),
    Label(String, String),
}

#[derive(Debug, PartialEq, Clone)]
pub enum SetItem {
    Property(String, String, Expression),
    Label(String, String),
    PropertiesMap(String, Expression),
    PropertiesMapAdd(String, Expression),
}

#[derive(Debug, PartialEq, Clone)]
pub enum Clause {
    Create(Vec<Path>),
    Match(
        bool,
        Vec<Path>,
        Option<Condition>,
        Option<usize>,
        Option<usize>,
    ),
    Merge(Vec<Path>),
    Set(Vec<SetItem>),
    Remove(Vec<RemoveItem>),
    CreateIndex {
        label: String,
        property: String,
        index_type: crate::graph::IndexType,
    },
    DropIndex {
        label: String,
        property: String,
    },
    Unwind(Vec<ProjectionItem>),
    Delete(Vec<String>),
    Call(Box<Query>),
    Return(
        bool, // distinct
        Vec<ProjectionItem>,
        Option<Vec<OrderItem>>,
        Option<usize>,
        Option<usize>,
    ),
    With(
        bool, // distinct
        Vec<ProjectionItem>,
        Option<Vec<OrderItem>>,
        Option<usize>,
        Option<usize>,
    ),
}

#[derive(Debug, PartialEq, Clone)]
pub struct OrderItem {
    pub expr: Expression,
    pub asc: bool,
}

#[derive(Debug, PartialEq, Clone)]
pub struct Query {
    pub explain: bool,
    pub profile: bool,
    pub clauses: Vec<Clause>,
    /// Each boolean selects UNION ALL rather than UNION DISTINCT.
    pub unions: Vec<(bool, Query)>,
}

fn ws<'a, F, O, E: nom::error::ParseError<&'a str>>(
    inner: F,
) -> impl FnMut(&'a str) -> IResult<&'a str, O, E>
where
    F: FnMut(&'a str) -> IResult<&'a str, O, E>,
{
    delimited(multispace0, inner, multispace0)
}

fn identifier(input: &str) -> IResult<&str, &str> {
    recognize(pair(alpha1, many0(alt((alphanumeric1, tag("_"))))))(input)
}

fn keyword(word: &'static str) -> impl FnMut(&str) -> IResult<&str, &str> {
    move |input| {
        let (rest, matched) = nom::bytes::complete::tag_no_case(word)(input)?;
        if rest
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            return Err(nom::Err::Error(Error::new(
                input,
                nom::error::ErrorKind::Tag,
            )));
        }
        Ok((rest, matched))
    }
}

fn string_literal(input: &str) -> IResult<&str, &str> {
    alt((
        delimited(char('\''), take_while(|c| c != '\''), char('\'')),
        delimited(char('"'), take_while(|c| c != '"'), char('"')),
    ))(input)
}

fn property(input: &str) -> IResult<&str, (String, crate::property::PropertyValue)> {
    let (input, key) = ws(identifier)(input)?;
    let (input, _) = ws(char(':'))(input)?;
    let (input, val) = ws(alt((
        property_value_parser,
        map(identifier, |s| {
            crate::property::PropertyValue::String(s.to_string())
        }),
    )))(input)?;
    Ok((input, (key.to_string(), val)))
}

fn properties(input: &str) -> IResult<&str, HashMap<String, crate::property::PropertyValue>> {
    let (input, props) = delimited(
        ws(char('{')),
        separated_list1(ws(char(',')), property),
        ws(char('}')),
    )(input)?;

    let mut map = HashMap::new();
    for (k, v) in props {
        map.insert(k, v);
    }
    Ok((input, map))
}

fn node_pattern(input: &str) -> IResult<&str, NodePattern> {
    let (input, _) = ws(char('('))(input)?;
    let (input, variable) = opt(ws(identifier))(input)?;
    let (input, label) = opt(preceded(ws(char(':')), ws(identifier)))(input)?;
    let (input, props) = opt(ws(properties))(input)?;
    let (input, _) = ws(char(')'))(input)?;

    Ok((
        input,
        NodePattern {
            variable: variable.map(|s| s.to_string()),
            label: label.map(|s| s.to_string()),
            properties: props.unwrap_or_default(),
        },
    ))
}

fn var_length(input: &str) -> IResult<&str, (usize, Option<usize>)> {
    let (input, _) = ws(char('*'))(input)?;
    let (input, min) = opt(ws(nom::character::complete::digit1))(input)?;
    let (input, dots) = opt(ws(tag("..")))(input)?;

    let (input, max) = if dots.is_some() {
        opt(ws(nom::character::complete::digit1))(input)?
    } else {
        (input, None)
    };

    let min_val = min.map(|s| s.parse::<usize>().unwrap()).unwrap_or(1);

    let max_val = if dots.is_some() {
        max.map(|s| s.parse::<usize>().unwrap())
    } else if min.is_some() {
        Some(min_val)
    } else {
        None
    };

    Ok((input, (min_val, max_val)))
}

fn rel_pattern(input: &str) -> IResult<&str, RelPattern> {
    let (input, left) = ws(alt((tag("<-"), tag("-"))))(input)?;
    let (input, details) = opt(delimited(
        ws(char('[')),
        tuple((
            opt(ws(identifier)),
            opt(preceded(ws(char(':')), ws(identifier))),
            opt(ws(properties)),
            opt(ws(var_length)),
        )),
        ws(char(']')),
    ))(input)?;
    let (input, right) = ws(alt((tag("->"), tag("-"))))(input)?;
    let direction = match (left, right) {
        ("-", "->") => RelDirection::Outgoing,
        ("<-", "-") => RelDirection::Incoming,
        ("-", "-") => RelDirection::Undirected,
        _ => {
            return Err(nom::Err::Error(Error::new(
                input,
                nom::error::ErrorKind::Tag,
            )))
        }
    };
    let (variable, label, props, length) = details.unwrap_or((None, None, None, None));

    Ok((
        input,
        RelPattern {
            variable: variable.map(|s| s.to_string()),
            label: label.map(|s| s.to_string()),
            properties: props.unwrap_or_default(),
            length,
            direction,
        },
    ))
}

fn path(input: &str) -> IResult<&str, Path> {
    let (input, bound_opt) = opt(pair(ws(identifier), ws(char('='))))(input)?;
    let bound_variable = bound_opt.map(|(id, _)| id.to_string());

    // Check for shortestPath
    let (input, shortest_opt) = opt(ws(alt((tag("shortestPath"), tag("SHORTESTPATH")))))(input)?;
    let is_shortest = shortest_opt.is_some();

    let (input, _) = if is_shortest {
        ws(char('('))(input)?
    } else {
        (input, '(')
    };

    let (input, start) = node_pattern(input)?;
    let (input, edges) = many0(pair(ws(rel_pattern), ws(node_pattern)))(input)?;

    let (input, _) = if is_shortest {
        ws(char(')'))(input)?
    } else {
        (input, ')')
    };

    Ok((
        input,
        Path {
            bound_variable,
            start,
            edges,
            shortest_path: is_shortest,
        },
    ))
}

fn create_clause(input: &str) -> IResult<&str, Clause> {
    let (input, _) = ws(alt((tag("CREATE"), tag("create"))))(input)?;
    let (input, paths) = separated_list1(ws(char(',')), path)(input)?;
    Ok((input, Clause::Create(paths)))
}

fn number_literal(input: &str) -> IResult<&str, f64> {
    let (input, num_str) = recognize(tuple((
        opt(char('-')),
        digit1,
        opt(tuple((char('.'), digit1))),
    )))(input)?;
    Ok((input, num_str.parse().unwrap()))
}

fn boolean_literal(input: &str) -> IResult<&str, bool> {
    let (input, b_str) = alt((tag("true"), tag("TRUE"), tag("false"), tag("FALSE")))(input)?;
    // Ensure word boundary to prevent partial matches like "true_story"
    if let Ok((_, _)) = nom::character::complete::satisfy::<_, &str, nom::error::Error<&str>>(|c| {
        c.is_alphanumeric() || c == '_'
    })(input)
    {
        return Err(nom::Err::Error(nom::error::Error::new(
            input,
            nom::error::ErrorKind::Tag,
        )));
    }
    let val = match b_str {
        "true" | "TRUE" => true,
        "false" | "FALSE" => false,
        _ => unreachable!(),
    };
    Ok((input, val))
}

fn property_value_parser(input: &str) -> IResult<&str, crate::property::PropertyValue> {
    alt((
        map(string_literal, |s| {
            crate::property::PropertyValue::String(s.to_string())
        }),
        map(number_literal, crate::property::PropertyValue::Number),
        map(boolean_literal, crate::property::PropertyValue::Boolean),
    ))(input)
}

fn parameter(input: &str) -> IResult<&str, Expression> {
    let (input, _) = ws(char('$'))(input)?;
    let (input, param_name) = ws(identifier)(input)?;
    Ok((input, Expression::Parameter(param_name.to_string())))
}

fn primary_expression(input: &str) -> IResult<&str, Expression> {
    alt((
        |input| {
            let (input, _) = ws(keyword("NONE"))(input)?;
            let (input, _) = ws(char('('))(input)?;
            let (input, variable) = ws(identifier)(input)?;
            let (input, _) = ws(keyword("IN"))(input)?;
            let (input, list) = expression(input)?;
            let (input, _) = ws(keyword("WHERE"))(input)?;
            let (input, predicate) = condition_or(input)?;
            let (input, _) = ws(char(')'))(input)?;
            Ok((
                input,
                Expression::None {
                    variable: variable.to_string(),
                    list: Box::new(list),
                    predicate: Box::new(predicate),
                },
            ))
        },
        delimited(ws(char('(')), expression, ws(char(')'))),
        map(ws(string_literal), |s| {
            Expression::StringLiteral(s.to_string())
        }),
        map(ws(number_literal), Expression::NumberLiteral),
        map(ws(boolean_literal), Expression::BooleanLiteral),
        map(
            tuple((ws(identifier), char('.'), ws(identifier))),
            |(var, _, prop)| Expression::Property(var.to_string(), prop.to_string()),
        ),
        map(
            tuple((
                ws(identifier),
                ws(char('(')),
                separated_list0(ws(char(',')), expression),
                ws(char(')')),
            )),
            |(func, _, args, _)| Expression::Function(func.to_string(), args),
        ),
        parameter,
        map(ws(identifier), |var| Expression::Variable(var.to_string())),
        |i| {
            let (i, list) = delimited(
                ws(char('[')),
                nom::multi::separated_list0(ws(char(',')), expression),
                ws(char(']')),
            )(i)?;
            Ok((i, Expression::List(list)))
        },
        |i| {
            let (i, pairs) = delimited(
                ws(char('{')),
                nom::multi::separated_list0(
                    ws(char(',')),
                    tuple((
                        ws(alt((
                            map(identifier, |s| s.to_string()),
                            map(string_literal, |s| s.to_string()),
                        ))),
                        ws(char(':')),
                        expression,
                    )),
                ),
                ws(char('}')),
            )(i)?;
            let mut map = std::collections::HashMap::new();
            for (k, _, v) in pairs {
                map.insert(k.to_string(), v);
            }
            Ok((i, Expression::Map(map)))
        },
    ))(input)
}

fn power_expression(input: &str) -> IResult<&str, Expression> {
    let (input, mut expr) = primary_expression(input)?;
    if let Ok((next_input, (_, right))) = tuple((ws(char('^')), power_expression))(input) {
        expr = Expression::Math(Box::new(expr), MathOp::Power, Box::new(right));
        return Ok((next_input, expr));
    }
    Ok((input, expr))
}

fn factor_expression(input: &str) -> IResult<&str, Expression> {
    let (mut input, mut expr) = power_expression(input)?;
    while let Ok((next_input, (op_char, right))) =
        tuple((ws(alt((char('*'), char('/'), char('%')))), power_expression))(input)
    {
        let op = match op_char {
            '*' => MathOp::Multiply,
            '/' => MathOp::Divide,
            '%' => MathOp::Modulo,
            _ => unreachable!(),
        };
        expr = Expression::Math(Box::new(expr), op, Box::new(right));
        input = next_input;
    }
    Ok((input, expr))
}

fn math_expression(input: &str) -> IResult<&str, Expression> {
    let (mut input, mut expr) = factor_expression(input)?;
    while let Ok((next_input, (op_char, right))) =
        tuple((ws(alt((char('+'), char('-')))), factor_expression))(input)
    {
        let op = match op_char {
            '+' => MathOp::Add,
            '-' => MathOp::Subtract,
            _ => unreachable!(),
        };
        expr = Expression::Math(Box::new(expr), op, Box::new(right));
        input = next_input;
    }
    Ok((input, expr))
}

pub fn expression(input: &str) -> IResult<&str, Expression> {
    math_expression(input)
}

fn compare_op(input: &str) -> IResult<&str, CompareOp> {
    alt((
        map(tag(">="), |_| CompareOp::Gte),
        map(tag("<="), |_| CompareOp::Lte),
        map(tag("!="), |_| CompareOp::Neq),
        map(tag("<>"), |_| CompareOp::Neq),
        map(tag(">"), |_| CompareOp::Gt),
        map(tag("<"), |_| CompareOp::Lt),
        map(tag("=~"), |_| CompareOp::RegexMatch),
        map(tag("="), |_| CompareOp::Eq),
        map(nom::bytes::complete::tag_no_case("STARTS WITH"), |_| {
            CompareOp::StartsWith
        }),
        map(nom::bytes::complete::tag_no_case("ENDS WITH"), |_| {
            CompareOp::EndsWith
        }),
        map(nom::bytes::complete::tag_no_case("CONTAINS"), |_| {
            CompareOp::Contains
        }),
        map(nom::bytes::complete::tag_no_case("IN"), |_| CompareOp::In),
    ))(input)
}

fn condition_base(input: &str) -> IResult<&str, Condition> {
    alt((
        map(
            tuple((
                ws(nom::bytes::complete::tag_no_case("EXISTS")),
                ws(char('{')),
                query_body,
                ws(char('}')),
            )),
            |(_, _, query, _)| Condition::Exists(Box::new(query)),
        ),
        map(
            tuple((ws(keyword("NOT")), ws(condition_base))),
            |(_, cond)| Condition::Not(Box::new(cond)),
        ),
        map(
            tuple((
                expression,
                ws(nom::bytes::complete::tag_no_case("IS")),
                ws(nom::bytes::complete::tag_no_case("NOT")),
                ws(nom::bytes::complete::tag_no_case("NULL")),
            )),
            |(expr, _, _, _)| Condition::IsNotNull(expr),
        ),
        map(
            tuple((
                expression,
                ws(nom::bytes::complete::tag_no_case("IS")),
                ws(nom::bytes::complete::tag_no_case("NULL")),
            )),
            |(expr, _, _)| Condition::IsNull(expr),
        ),
        map(
            tuple((expression, ws(compare_op), expression)),
            |(left, op, right)| Condition::Compare { left, op, right },
        ),
        map(
            tuple((ws(identifier), ws(char(':')), ws(identifier))),
            |(variable, _, label)| Condition::HasLabel {
                variable: variable.to_string(),
                label: label.to_string(),
            },
        ),
        // Try scalar comparisons first: `(n.age + 1) > 2` must not be
        // consumed as a standalone parenthesized boolean expression.
        delimited(ws(char('(')), ws(condition_or), ws(char(')'))),
        map(expression, Condition::Boolean),
    ))(input)
}

fn condition_and(input: &str) -> IResult<&str, Condition> {
    let (mut input, mut cond) = condition_base(input)?;
    while let Ok((next_input_after, _)) = ws(keyword("AND"))(input) {
        let (next_input_after, right) = condition_base(next_input_after)?;
        cond = Condition::And(Box::new(cond), Box::new(right));
        input = next_input_after;
    }
    Ok((input, cond))
}

fn condition_or(input: &str) -> IResult<&str, Condition> {
    let (mut input, mut cond) = condition_and(input)?;
    while let Ok((next_input_after, _)) = ws(keyword("OR"))(input) {
        let (next_input_after, right) = condition_and(next_input_after)?;
        cond = Condition::Or(Box::new(cond), Box::new(right));
        input = next_input_after;
    }
    Ok((input, cond))
}

pub fn where_clause(input: &str) -> IResult<&str, Condition> {
    let (input, _) = ws(alt((tag("WHERE"), tag("where"))))(input)?;
    condition_or(input)
}

use nom::multi::separated_list0;

fn order_by_clause(input: &str) -> IResult<&str, Vec<OrderItem>> {
    let (input, _) = ws(alt((tag("ORDER BY"), tag("order by"))))(input)?;
    separated_list1(
        ws(char(',')),
        map(
            pair(
                expression,
                opt(ws(alt((tag("ASC"), tag("asc"), tag("DESC"), tag("desc"))))),
            ),
            |(expr, dir)| {
                let asc = match dir {
                    Some("DESC") | Some("desc") => false,
                    _ => true,
                };
                OrderItem { expr, asc }
            },
        ),
    )(input)
}

fn match_clause(input: &str) -> IResult<&str, Clause> {
    let (input, optional) = opt(ws(alt((tag("OPTIONAL MATCH"), tag("optional match")))))(input)?;
    let (input, _) = if optional.is_none() {
        ws(alt((tag("MATCH"), tag("match"))))(input)?
    } else {
        (input, "")
    };

    let is_optional = optional.is_some();

    let (input, paths) = separated_list1(ws(char(',')), path)(input)?;
    let (input, condition) = opt(where_clause)(input)?;
    let (input, skip) = opt(preceded(ws(alt((tag("SKIP"), tag("skip")))), ws(digit1)))(input)?;
    let skip_val = skip.and_then(|s| s.parse::<usize>().ok());
    let (input, limit) = opt(preceded(ws(alt((tag("LIMIT"), tag("limit")))), ws(digit1)))(input)?;
    let limit_val = limit.and_then(|s| s.parse::<usize>().ok());
    Ok((
        input,
        Clause::Match(is_optional, paths, condition, skip_val, limit_val),
    ))
}

fn projection_item(input: &str) -> IResult<&str, ProjectionItem> {
    alt((
        map(ws(char('*')), |_| ProjectionItem::Star),
        |i| {
            let (i, func) = ws(alt((
                tag("COUNT"),
                tag("count"),
                tag("COLLECT"),
                tag("collect"),
                tag("UNIQUE"),
                tag("unique"),
                tag("MIN"),
                tag("min"),
                tag("MAX"),
                tag("max"),
                tag("SUM"),
                tag("sum"),
                tag("AVG"),
                tag("avg"),
            )))(i)?;
            let (i, _) = ws(char('('))(i)?;
            let (i, expr) = alt((
                map(ws(char('*')), |_| Expression::Variable("*".to_string())),
                expression,
            ))(i)?;
            let (i, _) = ws(char(')'))(i)?;
            let (i, alias) = opt(preceded(ws(alt((tag("AS"), tag("as")))), ws(identifier)))(i)?;
            Ok((
                i,
                ProjectionItem::Aggregate {
                    func: func.to_uppercase(),
                    expr,
                    alias: alias.map(|s| s.to_string()),
                },
            ))
        },
        |i| {
            let (i, expr) = expression(i)?;
            let (i, alias) = opt(preceded(ws(alt((tag("AS"), tag("as")))), ws(identifier)))(i)?;

            if alias.is_none() {
                match &expr {
                    Expression::Variable(v) => return Ok((i, ProjectionItem::Variable(v.clone()))),
                    Expression::Property(v, p) => {
                        return Ok((i, ProjectionItem::Property(v.clone(), p.clone())))
                    }
                    Expression::Function(func, args) => {
                        return Ok((
                            i,
                            ProjectionItem::Function {
                                func: func.clone(),
                                args: args.clone(),
                                alias: None,
                            },
                        ))
                    }
                    _ => {}
                }
            } else {
                let alias_str = alias.clone().unwrap().to_string();
                match &expr {
                    Expression::Variable(v) => {
                        return Ok((i, ProjectionItem::AliasedVariable(v.clone(), alias_str)))
                    }
                    Expression::Property(v, p) => {
                        return Ok((
                            i,
                            ProjectionItem::AliasedProperty(v.clone(), p.clone(), alias_str),
                        ))
                    }
                    Expression::Function(func, args) => {
                        return Ok((
                            i,
                            ProjectionItem::Function {
                                func: func.clone(),
                                args: args.clone(),
                                alias: Some(alias_str),
                            },
                        ))
                    }
                    _ => {}
                }
            }

            Ok((
                i,
                ProjectionItem::Expression {
                    expr,
                    alias: alias.map(|s| s.to_string()),
                },
            ))
        },
    ))(input)
}

fn return_clause(input: &str) -> IResult<&str, Clause> {
    let (input, _) = ws(alt((tag("RETURN"), tag("return"))))(input)?;
    let (input, distinct) = opt(ws(alt((tag("DISTINCT"), tag("distinct")))))(input)?;
    let (input, vars) = separated_list1(ws(char(',')), projection_item)(input)?;
    let (input, order_by) = opt(order_by_clause)(input)?;
    let (input, skip) = opt(preceded(ws(alt((tag("SKIP"), tag("skip")))), ws(digit1)))(input)?;
    let skip_val = skip.and_then(|s| s.parse::<usize>().ok());
    let (input, limit) = opt(preceded(ws(alt((tag("LIMIT"), tag("limit")))), ws(digit1)))(input)?;
    let limit_val = limit.and_then(|s| s.parse::<usize>().ok());
    Ok((
        input,
        Clause::Return(distinct.is_some(), vars, order_by, skip_val, limit_val),
    ))
}

fn with_clause(input: &str) -> IResult<&str, Clause> {
    let (input, _) = ws(alt((tag("WITH"), tag("with"))))(input)?;
    let (input, distinct) = opt(ws(alt((tag("DISTINCT"), tag("distinct")))))(input)?;
    let (input, vars) = separated_list0(ws(char(',')), projection_item)(input)?;
    let (input, order_by) = opt(order_by_clause)(input)?;
    let (input, skip) = opt(preceded(ws(alt((tag("SKIP"), tag("skip")))), ws(digit1)))(input)?;
    let skip_val = skip.and_then(|s| s.parse::<usize>().ok());
    let (input, limit) = opt(preceded(ws(alt((tag("LIMIT"), tag("limit")))), ws(digit1)))(input)?;
    let limit_val = limit.and_then(|s| s.parse::<usize>().ok());
    Ok((
        input,
        Clause::With(distinct.is_some(), vars, order_by, skip_val, limit_val),
    ))
}

fn create_index_clause(input: &str) -> IResult<&str, Clause> {
    let (input, _) = ws(alt((tag("CREATE"), tag("create"))))(input)?;

    let (input, index_type_opt) = opt(ws(alt((
        tag("BTREE"),
        tag("btree"),
        tag("HASH"),
        tag("hash"),
    ))))(input)?;

    let (input, _) = ws(alt((tag("INDEX ON"), tag("index on"))))(input)?;

    let (input, label) = preceded(ws(char(':')), ws(identifier))(input)?;
    let (input, property) = delimited(
        ws(char('(')),
        separated_list1(ws(char(',')), ws(identifier)),
        ws(char(')')),
    )(input)?;

    let index_type = match index_type_opt {
        Some(s) if s.eq_ignore_ascii_case("BTREE") => crate::graph::IndexType::BTree,
        _ => crate::graph::IndexType::Hash,
    };

    Ok((
        input,
        Clause::CreateIndex {
            label: label.to_string(),
            property: property.join(","),
            index_type,
        },
    ))
}

fn drop_index_clause(input: &str) -> IResult<&str, Clause> {
    let (input, _) = ws(alt((tag("DROP"), tag("drop"))))(input)?;
    let (input, _) = ws(alt((tag("INDEX"), tag("index"))))(input)?;
    let (input, _) = ws(alt((tag("ON"), tag("on"))))(input)?;

    let (input, label) = preceded(ws(char(':')), ws(identifier))(input)?;
    let (input, property) = delimited(
        ws(char('(')),
        separated_list1(ws(char(',')), ws(identifier)),
        ws(char(')')),
    )(input)?;

    Ok((
        input,
        Clause::DropIndex {
            label: label.to_string(),
            property: property.join(","),
        },
    ))
}

fn merge_clause(input: &str) -> IResult<&str, Clause> {
    let (input, _) = ws(alt((tag("MERGE"), tag("merge"))))(input)?;
    let (input, paths) = separated_list1(ws(char(',')), path)(input)?;
    Ok((input, Clause::Merge(paths)))
}

fn set_item(input: &str) -> IResult<&str, SetItem> {
    let (input, var) = ws(identifier)(input)?;
    let var_str = var.to_string();

    let (input, item) = alt((
        |i| {
            let (i, _) = ws(tag("+="))(i)?;
            let (i, val) = ws(expression)(i)?;
            Ok((i, SetItem::PropertiesMapAdd(var_str.clone(), val)))
        },
        |i| {
            let (i, _) = ws(char('='))(i)?;
            let (i, val) = ws(expression)(i)?;
            Ok((i, SetItem::PropertiesMap(var_str.clone(), val)))
        },
        |i| {
            let (i, _) = ws(char('.'))(i)?;
            let (i, prop) = ws(identifier)(i)?;
            let (i, _) = ws(char('='))(i)?;
            let (i, val) = ws(expression)(i)?;
            Ok((i, SetItem::Property(var_str.clone(), prop.to_string(), val)))
        },
        |i| {
            let (i, _) = ws(char(':'))(i)?;
            let (i, label) = ws(identifier)(i)?;
            Ok((i, SetItem::Label(var_str.clone(), label.to_string())))
        },
    ))(input)?;

    Ok((input, item))
}

fn set_clause(input: &str) -> IResult<&str, Clause> {
    let (input, _) = ws(alt((tag("SET"), tag("set"))))(input)?;
    let (input, items) = separated_list1(ws(char(',')), set_item)(input)?;
    Ok((input, Clause::Set(items)))
}

fn unwind_clause(input: &str) -> IResult<&str, Clause> {
    let (input, _) = ws(alt((tag("UNWIND"), tag("unwind"))))(input)?;
    let (input, vars) = separated_list1(ws(char(',')), projection_item)(input)?;
    Ok((input, Clause::Unwind(vars)))
}

fn remove_item(input: &str) -> IResult<&str, RemoveItem> {
    let (input, var) = ws(identifier)(input)?;
    let var_str = var.to_string();

    let (input, item) = alt((
        |i| {
            let (i, _) = ws(char('.'))(i)?;
            let (i, prop) = ws(identifier)(i)?;
            Ok((i, RemoveItem::Property(var_str.clone(), prop.to_string())))
        },
        |i| {
            let (i, _) = ws(char(':'))(i)?;
            let (i, label) = ws(identifier)(i)?;
            Ok((i, RemoveItem::Label(var_str.clone(), label.to_string())))
        },
    ))(input)?;

    Ok((input, item))
}

fn remove_clause(input: &str) -> IResult<&str, Clause> {
    let (input, _) = ws(alt((tag("REMOVE"), tag("remove"))))(input)?;
    let (input, items) = separated_list1(ws(char(',')), remove_item)(input)?;
    Ok((input, Clause::Remove(items)))
}

fn delete_clause(input: &str) -> IResult<&str, Clause> {
    let (input, _) = ws(alt((tag("DELETE"), tag("delete"))))(input)?;
    let (input, vars) = separated_list1(ws(char(',')), ws(identifier))(input)?;
    Ok((
        input,
        Clause::Delete(vars.into_iter().map(|s| s.to_string()).collect()),
    ))
}

fn call_clause(input: &str) -> IResult<&str, Clause> {
    let (input, _) = ws(alt((tag("CALL"), tag("call"))))(input)?;
    let (input, _) = ws(char('{'))(input)?;
    let (input, query) = query_body(input)?;
    let (input, _) = ws(char('}'))(input)?;
    Ok((input, Clause::Call(Box::new(query))))
}

fn clause(input: &str) -> IResult<&str, Clause> {
    alt((
        create_index_clause,
        drop_index_clause,
        create_clause,
        match_clause,
        merge_clause,
        set_clause,
        remove_clause,
        with_clause,
        return_clause,
        unwind_clause,
        delete_clause,
        call_clause,
    ))(input)
}

fn query_body(input: &str) -> IResult<&str, Query> {
    let (mut input, clauses) = many1(ws(clause))(input)?;
    let mut unions = Vec::new();
    while let Ok((next, _)) = ws(keyword("UNION"))(input) {
        let (next, all) = opt(ws(keyword("ALL")))(next)?;
        let (next, _) = if all.is_none() {
            opt(ws(keyword("DISTINCT")))(next)?
        } else {
            (next, None)
        };
        let (next, clauses) = many1(ws(clause))(next)?;
        unions.push((
            all.is_some(),
            Query {
                explain: false,
                profile: false,
                clauses,
                unions: Vec::new(),
            },
        ));
        input = next;
    }
    Ok((
        input,
        Query {
            explain: false,
            profile: false,
            clauses,
            unions,
        },
    ))
}

pub fn parse_query(input: &str) -> IResult<&str, Query> {
    let (input, explain_opt) = opt(ws(alt((tag("EXPLAIN"), tag("explain")))))(input)?;
    let (input, profile_opt) = opt(ws(alt((tag("PROFILE"), tag("profile")))))(input)?;
    let (input, mut query) = all_consuming(ws(query_body))(input)?;
    query.explain = explain_opt.is_some();
    query.profile = profile_opt.is_some();
    Ok((input, query))
}
