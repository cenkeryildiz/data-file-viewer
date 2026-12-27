use std::collections::HashMap;

use crate::error::{ParseError, ParseResult};
use crate::functions::{define_function_full, ArgType, FunctionContext, FunctionSpec};
use crate::parse_node::ParseNode;

pub fn register(map: &mut HashMap<&'static str, FunctionSpec>) {
    define_function_full(
        map,
        &["\\raisebox"],
        "raisebox",
        2,
        0,
        Some(vec![ArgType::Size, ArgType::HBox]),
        false,
        true,
        true,
        false,
        false,
        handle_raisebox,
    );

    // \raise{dy}{math} / \lower{dy}{math}: the body stays in the surrounding math style
    // (MathJax-identical); \raisebox would force text style.
    define_function_full(
        map,
        &["\\raise", "\\lower"],
        "raisebox",
        2,
        0,
        Some(vec![ArgType::Size, ArgType::Math]),
        false,
        false,
        true,
        false,
        false,
        handle_raise_math,
    );
}

fn handle_raise_math(
    ctx: &mut FunctionContext,
    args: Vec<ParseNode>,
    _opt_args: Vec<Option<ParseNode>>,
) -> ParseResult<ParseNode> {
    let mut args = args.into_iter();
    let mut dy = match args.next() {
        Some(ParseNode::Size { value, .. }) => value,
        _ => return Err(ParseError::msg("Expected size for \\raise")),
    };
    if ctx.func_name == "\\lower" {
        dy.number = -dy.number;
    }
    Ok(ParseNode::RaiseBox {
        mode: ctx.parser.mode,
        dy,
        // a bare single node would skip the row-level script spacing of a group
        body: Box::new(ParseNode::OrdGroup {
            mode: ctx.parser.mode,
            body: vec![args.next().unwrap()],
            semisimple: None,
            loc: None,
        }),
        loc: None,
    })
}

fn handle_raisebox(
    ctx: &mut FunctionContext,
    args: Vec<ParseNode>,
    _opt_args: Vec<Option<ParseNode>>,
) -> ParseResult<ParseNode> {
    let mut args = args.into_iter();
    let dy = match args.next() {
        Some(ParseNode::Size { value, .. }) => value,
        _ => return Err(ParseError::msg("Expected size for \\raisebox")),
    };
    let body = args.next().unwrap();

    Ok(ParseNode::RaiseBox {
        mode: ctx.parser.mode,
        dy,
        body: Box::new(body),
        loc: None,
    })
}
