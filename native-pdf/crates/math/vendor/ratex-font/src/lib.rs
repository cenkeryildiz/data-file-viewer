mod data;
pub mod font_id;
pub mod math_alpha;
pub mod metrics;
pub mod newcm;
pub mod symbols;

pub use font_id::FontId;

/// Explicit text face selecting a qualified NewCM text profile (default: normal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextFace {
    #[default]
    Normal,
    Bold,
    Italic,
    Mono,
    Sans,
}
pub use math_alpha::{font_and_metric_for_mathematical_alphanumeric, katex_ttf_glyph_char};
pub use metrics::{
    get_char_metrics, get_char_metrics_for_mode, get_char_metrics_with_fallback,
    get_global_metrics, CharMetrics, MathConstants, MATH_CONSTANTS_BY_SIZE,
};
pub use symbols::{
    get_math_symbol, get_symbol, get_symbol_render_spec, get_text_symbol, Group, Mode, SymbolFont,
    SymbolInfo, SymbolRenderSpec,
};
