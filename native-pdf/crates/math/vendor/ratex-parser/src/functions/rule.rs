use std::collections::HashMap;

use crate::error::{ParseError, ParseResult};
use crate::functions::{define_function_full, ArgType, FunctionContext, FunctionSpec};
use crate::parse_node::{Measurement, ParseNode};

pub fn register(map: &mut HashMap<&'static str, FunctionSpec>) {
    define_function_full(
        map,
        &["\\rule"],
        "rule",
        2,
        1,
        Some(vec![ArgType::Size, ArgType::Size, ArgType::Size]),
        false,
        true,
        true,
        false,
        false,
        handle_rule,
    );

    // \Rule{width}{height}{depth} = \rule[-depth]{width}{height+depth} (reference-identical).
    define_function_full(
        map,
        &["\\Rule"],
        "rule",
        3,
        0,
        Some(vec![ArgType::Size, ArgType::Size, ArgType::Size]),
        false,
        true,
        true,
        false,
        false,
        handle_big_rule,
    );
}

fn handle_big_rule(
    ctx: &mut FunctionContext,
    args: Vec<ParseNode>,
    _opt_args: Vec<Option<ParseNode>>,
) -> ParseResult<ParseNode> {
    let mut dims = args.into_iter().map(|n| match n {
        ParseNode::Size { value, .. } => Ok(value),
        _ => Err(ParseError::msg("Expected size for \\Rule")),
    });
    let (width, height, depth) = (
        dims.next().unwrap()?,
        dims.next().unwrap()?,
        dims.next().unwrap()?,
    );
    if height.unit != depth.unit {
        // shortcut: mixed height/depth units are refused, not converted; upgrade if a real input needs them
        return Err(ParseError::msg("\\Rule needs height and depth in one unit"));
    }
    Ok(ParseNode::Rule {
        mode: ctx.parser.mode,
        shift: Some(Measurement {
            number: -depth.number,
            unit: depth.unit.clone(),
        }),
        width,
        height: Measurement {
            number: height.number + depth.number,
            unit: height.unit,
        },
        loc: None,
    })
}

fn handle_rule(
    ctx: &mut FunctionContext,
    args: Vec<ParseNode>,
    opt_args: Vec<Option<ParseNode>>,
) -> ParseResult<ParseNode> {
    let shift = opt_args.into_iter().next().flatten().and_then(|n| {
        if let ParseNode::Size { value, .. } = n {
            Some(value)
        } else {
            None
        }
    });

    let mut args = args.into_iter();
    let width = match args.next() {
        Some(ParseNode::Size { value, .. }) => value,
        _ => return Err(ParseError::msg("Expected size for \\rule width")),
    };
    let height = match args.next() {
        Some(ParseNode::Size { value, .. }) => value,
        _ => return Err(ParseError::msg("Expected size for \\rule height")),
    };

    Ok(ParseNode::Rule {
        mode: ctx.parser.mode,
        shift,
        width,
        height,
        loc: None,
    })
}
