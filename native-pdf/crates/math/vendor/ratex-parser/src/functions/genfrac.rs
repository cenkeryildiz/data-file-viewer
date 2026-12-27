use std::collections::HashMap;

use crate::error::ParseResult;
use crate::functions::delimsizing::check_delimiter;
use crate::functions::{define_function_full, ArgType, FunctionContext, FunctionSpec};
use crate::parse_node::{Measurement, ParseNode, StyleStr};

pub fn register(map: &mut HashMap<&'static str, FunctionSpec>) {
    // \frac, \dfrac, \tfrac, \cfrac, \binom, \dbinom, \tbinom
    define_function_full(
        map,
        &[
            "\\cfrac",
            "\\dfrac",
            "\\frac",
            "\\tfrac",
            "\\dbinom",
            "\\binom",
            "\\tbinom",
            "\\\\atopfrac",
            "\\\\bracefrac",
            "\\\\brackfrac",
        ],
        "genfrac",
        2,
        0,
        None,
        true,  // allowed_in_argument
        false, // allowed_in_text
        true,  // allowed_in_math
        false, // infix
        false, // primitive
        handle_genfrac,
    );

    // \genfrac{left}{right}{bar-size}{style}{numer}{denom}
    define_function_full(
        map,
        &["\\genfrac"],
        "genfrac",
        6,
        0,
        Some(vec![
            ArgType::Math,
            ArgType::Math,
            ArgType::Size,
            ArgType::Text,
            ArgType::Math,
            ArgType::Math,
        ]),
        true,
        false,
        true,
        false,
        false,
        handle_genfrac_full,
    );

    // Infix: \over, \choose, \atop, \brace, \brack
    define_function_full(
        map,
        &["\\over", "\\choose", "\\atop", "\\brace", "\\brack"],
        "infix",
        0,
        0,
        None,
        false,
        false,
        true,
        true, // infix
        false,
        handle_infix,
    );

    // \above{size} — infix with bar size
    define_function_full(
        map,
        &["\\above"],
        "infix",
        1,
        0,
        Some(vec![ArgType::Size]),
        false,
        false,
        true,
        true, // infix
        false,
        handle_above_infix,
    );

    // TeX primitives with fences: `a \overwithdelims() b`, `\atopwithdelims`, `\abovewithdelims() 1pt`
    define_function_full(
        map,
        &["\\overwithdelims", "\\atopwithdelims"],
        "infix",
        2,
        0,
        Some(vec![ArgType::Primitive, ArgType::Primitive]),
        false,
        false,
        true,
        true, // infix
        false,
        handle_withdelims_infix,
    );
    define_function_full(
        map,
        &["\\abovewithdelims"],
        "infix",
        3,
        0,
        Some(vec![ArgType::Primitive, ArgType::Primitive, ArgType::Size]),
        false,
        false,
        true,
        true, // infix
        false,
        handle_withdelims_infix,
    );

    // \\abovefrac — internal 3-arg handler for \above
    define_function_full(
        map,
        &["\\\\abovefrac"],
        "genfrac",
        3,
        0,
        Some(vec![ArgType::Math, ArgType::Size, ArgType::Math]),
        false,
        false,
        true,
        false,
        false,
        handle_abovefrac,
    );
}

fn handle_genfrac(
    ctx: &mut FunctionContext,
    args: Vec<ParseNode>,
    _opt_args: Vec<Option<ParseNode>>,
) -> ParseResult<ParseNode> {
    let numer = args[0].clone();
    let denom = args[1].clone();
    let func_name = &ctx.func_name;
    let mode = ctx.parser.mode;

    let (has_bar_line, left_delim, right_delim) = match func_name.as_str() {
        "\\cfrac" | "\\dfrac" | "\\frac" | "\\tfrac" => (true, None, None),
        "\\\\atopfrac" => (false, None, None),
        "\\dbinom" | "\\binom" | "\\tbinom" => {
            (false, Some("(".to_string()), Some(")".to_string()))
        }
        "\\\\bracefrac" => (false, Some("\\{".to_string()), Some("\\}".to_string())),
        "\\\\brackfrac" => (false, Some("[".to_string()), Some("]".to_string())),
        _ => (true, None, None),
    };

    let continued = func_name == "\\cfrac";

    let frac = ParseNode::GenFrac {
        mode,
        continued,
        numer: Box::new(numer),
        denom: Box::new(denom),
        has_bar_line,
        left_delim,
        right_delim,
        bar_size: None,
        loc: None,
    };

    // Wrap in styling if needed
    let style = if continued || func_name.starts_with("\\d") {
        Some(StyleStr::Display)
    } else if func_name.starts_with("\\t") {
        Some(StyleStr::Text)
    } else {
        None
    };

    match style {
        Some(s) => Ok(ParseNode::Styling {
            mode,
            style: s,
            body: vec![frac],
            loc: None,
        }),
        None => Ok(frac),
    }
}

fn handle_genfrac_full(
    ctx: &mut FunctionContext,
    args: Vec<ParseNode>,
    _opt_args: Vec<Option<ParseNode>>,
) -> ParseResult<ParseNode> {
    let mode = ctx.parser.mode;
    let numer = args[4].clone();
    let denom = args[5].clone();

    let left_delim = extract_delim(&args[0]);
    let right_delim = extract_delim(&args[1]);

    let (has_bar_line, bar_size) = match &args[2] {
        ParseNode::Size {
            value, is_blank, ..
        } => {
            if *is_blank {
                (true, None)
            } else {
                let has = value.number > 0.0;
                (has, Some(value.clone()))
            }
        }
        _ => (true, None),
    };

    let style_strs = [
        StyleStr::Display,
        StyleStr::Text,
        StyleStr::Script,
        StyleStr::Scriptscript,
    ];
    let style = match &args[3] {
        ParseNode::OrdGroup { body, .. } if !body.is_empty() => {
            extract_textord_num(&body[0]).and_then(|n| style_strs.get(n).cloned())
        }
        node => extract_textord_num(node).and_then(|n| style_strs.get(n).cloned()),
    };

    let frac = ParseNode::GenFrac {
        mode,
        continued: false,
        numer: Box::new(numer),
        denom: Box::new(denom),
        has_bar_line,
        left_delim,
        right_delim,
        bar_size,
        loc: None,
    };

    match style {
        Some(s) => Ok(ParseNode::Styling {
            mode,
            style: s,
            body: vec![frac],
            loc: None,
        }),
        None => Ok(frac),
    }
}

fn extract_delim(node: &ParseNode) -> Option<String> {
    let text = match node {
        ParseNode::Atom { text, .. } => text.clone(),
        ParseNode::OrdGroup { body, .. } if body.len() == 1 => match &body[0] {
            ParseNode::Atom { text, .. } => text.clone(),
            _ => return None,
        },
        _ => return None,
    };
    if text == "." || text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn extract_textord_num(node: &ParseNode) -> Option<usize> {
    match node {
        ParseNode::TextOrd { text, .. } => text.parse().ok(),
        _ => None,
    }
}

fn handle_above_infix(
    ctx: &mut FunctionContext,
    args: Vec<ParseNode>,
    _opt_args: Vec<Option<ParseNode>>,
) -> ParseResult<ParseNode> {
    let size = match &args[0] {
        ParseNode::Size { value, .. } => Some(value.clone()),
        _ => None,
    };

    Ok(ParseNode::Infix {
        mode: ctx.parser.mode,
        replace_with: "\\\\abovefrac".to_string(),
        size,
        loc: None,
    })
}

/// Separates `replace_with` from the fences of the `...withdelims` primitives (see the shortcut below).
const FENCE_SEP: char = '\u{1}';

fn handle_withdelims_infix(
    ctx: &mut FunctionContext,
    args: Vec<ParseNode>,
    _opt_args: Vec<Option<ParseNode>>,
) -> ParseResult<ParseNode> {
    // `None` keeps the default rule; `\atopwithdelims` draws none; `\abovewithdelims` takes a size.
    let size = match (ctx.func_name.as_str(), args.get(2)) {
        ("\\atopwithdelims", _) => Some(Measurement {
            number: 0.0,
            unit: "pt".to_string(),
        }),
        (_, Some(ParseNode::Size { value, .. })) => Some(value.clone()),
        _ => None,
    };
    let left = check_delimiter(&args[0], &ctx.func_name)?;
    let right = check_delimiter(&args[1], &ctx.func_name)?;

    // shortcut: the fences ride in `replace_with` ("\\abovefrac", left, right) because a new `Infix`
    // field grows `ParseNode` and the stripped probe by ~50 KB; give `Infix` a field if it ever needs more.
    Ok(ParseNode::Infix {
        mode: ctx.parser.mode,
        replace_with: format!("\\\\abovefrac{FENCE_SEP}{left}{FENCE_SEP}{right}"),
        size,
        loc: None,
    })
}

fn handle_abovefrac(
    ctx: &mut FunctionContext,
    args: Vec<ParseNode>,
    _opt_args: Vec<Option<ParseNode>>,
) -> ParseResult<ParseNode> {
    let mode = ctx.parser.mode;
    let numer = args[0].clone();
    let denom = args[2].clone();

    let (bar_size, mut fences) = match &args[1] {
        ParseNode::Infix {
            size, replace_with, ..
        } => (size.clone(), replace_with.split(FENCE_SEP).skip(1)),
        _ => (None, "".split(FENCE_SEP).skip(1)),
    };
    let mut fence = || fences.next().filter(|d| *d != ".").map(str::to_string);
    let (left_delim, right_delim) = (fence(), fence());

    // No size means the default rule (`\overwithdelims`); `\above` always carries one.
    let has_bar_line = bar_size.as_ref().is_none_or(|m| m.number > 0.0);

    Ok(ParseNode::GenFrac {
        mode,
        continued: false,
        numer: Box::new(numer),
        denom: Box::new(denom),
        has_bar_line,
        left_delim,
        right_delim,
        bar_size,
        loc: None,
    })
}

fn handle_infix(
    ctx: &mut FunctionContext,
    _args: Vec<ParseNode>,
    _opt_args: Vec<Option<ParseNode>>,
) -> ParseResult<ParseNode> {
    let replace_with = match ctx.func_name.as_str() {
        "\\over" => "\\frac",
        "\\choose" => "\\binom",
        "\\atop" => "\\\\atopfrac",
        "\\brace" => "\\\\bracefrac",
        "\\brack" => "\\\\brackfrac",
        _ => "\\frac",
    };

    Ok(ParseNode::Infix {
        mode: ctx.parser.mode,
        replace_with: replace_with.to_string(),
        size: None,
        loc: None,
    })
}
