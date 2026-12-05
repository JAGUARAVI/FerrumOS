// Computed CSS style for the native Ferrum browser engine.
//
// `Style` is a small POD record.  During cascade resolution some fields are
// unset (sentinels below); after the cascade `finalize()` fills in defaults and
// layout can treat every field as authoritative.  Values are deliberately
// integer pixels: the renderer has an 8x16 bitmap font and no fontconfig, so
// font sizes map to 1x..4x integer glyph scales.

pub const I_UNSET: i16 = -1;
pub const W_UNSET: i16 = -2;
pub const W_AUTO: i16 = -1;

#[derive(Clone, Copy)]
pub struct Style {
    pub color: u32,
    pub color_set: bool,
    pub bg: u32,
    pub bg_set: bool,
    pub border_color: u32,
    pub border_color_set: bool,

    pub scale: u8,     // 0 unset, 1..=4 (8x16 glyph scaling)
    pub bold: u8,      // 0 unset, 1 on, 2 off
    pub italic: u8,    // 0 unset, 1 on, 2 off
    pub underline: u8, // 0 unset, 1 on, 2 off
    pub align: u8,     // 0 unset, 1 left, 2 center, 3 right
    pub display: u8,   // 0 unset, 1 none, 2 block, 3 inline, 4 inline-block, 5 flex

    pub mt: i16,
    pub mb: i16,
    pub ml: i16,
    pub mr: i16,
    pub pt: i16,
    pub pb: i16,
    pub pl: i16,
    pub pr: i16,
    pub border: i16,      // uniform border width, 0 = none
    pub border_left: i16, // extra left rule (blockquote etc.)
    pub radius: i16,

    pub w_px: i16,
    pub w_pct: i16,
    pub h_px: i16,
    pub h_pct: i16,
    pub min_w: i16,
    pub max_w: i16,
    pub min_h: i16,
    pub max_h: i16,
    pub line_h: i16,

    pub flex_dir: u8,    // 1 row, 2 column
    pub justify: u8,     // 1 start, 2 center, 3 end, 4 space-between
    pub align_items: u8, // 1 start, 2 center, 3 end, 4 stretch
    pub flex_grow: u8,
    pub gap: i16,
    /// 0 unset, 1 normal (collapsible whitespace, wrapping), 2 nowrap,
    /// 3 pre (preserve whitespace and newlines).
    pub white_space: u8,
    /// 0 unset, 1 uppercase, 2 lowercase.  Text-transform applies to the
    /// painted glyphs, not to the DOM text.
    pub text_case: u8,
    /// 0 unset, 1 line-through.
    pub strike: u8,
    /// Extra pixels between glyphs; /16 (CSS sub-pixel precision), 0 = none.
    pub letter_spacing: i16,
    /// 0 unset, 1..=204 (percent) / 255 when set; 255 is opaque.
    pub opacity: u8,
    /// The resolved `opacity` as a 0..=255 multiplier (255 = fully opaque).
    pub alpha: u8,
    /// 1 when `box-sizing: border-box` was set; layout subtracts the
    /// padding and border from the specified width/height.
    pub border_box: u8,
}

pub const DISPLAY_NONE: u8 = 1;
pub const DISPLAY_BLOCK: u8 = 2;
pub const DISPLAY_INLINE: u8 = 3;
pub const DISPLAY_INLINE_BLOCK: u8 = 4;
pub const DISPLAY_FLEX: u8 = 5;

pub const FLEX_ROW: u8 = 1;
pub const FLEX_COLUMN: u8 = 2;

impl Style {
    pub const fn blank() -> Self {
        Style {
            color: 0,
            color_set: false,
            bg: 0,
            bg_set: false,
            border_color: 0,
            border_color_set: false,
            scale: 0,
            bold: 0,
            italic: 0,
            underline: 0,
            align: 0,
            display: 0,
            mt: I_UNSET,
            mb: I_UNSET,
            ml: I_UNSET,
            mr: I_UNSET,
            pt: I_UNSET,
            pb: I_UNSET,
            pl: I_UNSET,
            pr: I_UNSET,
            border: I_UNSET,
            border_left: I_UNSET,
            radius: I_UNSET,
            w_px: W_UNSET,
            w_pct: I_UNSET,
            h_px: W_UNSET,
            h_pct: I_UNSET,
            min_w: I_UNSET,
            max_w: I_UNSET,
            min_h: I_UNSET,
            max_h: I_UNSET,
            line_h: I_UNSET,
            flex_dir: 0,
            justify: 0,
            align_items: 0,
            flex_grow: 0,
            gap: I_UNSET,
            white_space: 0,
            text_case: 0,
            strike: 0,
            letter_spacing: 0,
            opacity: 0,
            alpha: 255,
            border_box: 0,
        }
    }

    /// Start a child style: inherited properties are copied, box properties
    /// are reset so UA defaults and author rules can set them.
    pub fn inherit(&self) -> Style {
        let mut s = Style::blank();
        s.color = self.color;
        s.color_set = self.color_set;
        s.scale = self.scale;
        s.bold = self.bold;
        s.italic = self.italic;
        s.underline = self.underline;
        s.align = self.align;
        s.line_h = self.line_h;
        // `white-space`, `text-transform`, `letter-spacing` and `opacity`
        // are inherited CSS properties; the strike-through line is not.
        s.white_space = self.white_space;
        s.text_case = self.text_case;
        s.letter_spacing = self.letter_spacing;
        s.opacity = self.opacity;
        s.alpha = self.alpha;
        s
    }

    /// Merge a partial style (rule / inline declaration) over this one.
    pub fn apply(&mut self, o: &Style) {
        if o.color_set {
            self.color = o.color;
            self.color_set = true;
        }
        if o.bg_set {
            self.bg = o.bg;
            self.bg_set = true;
        }
        if o.border_color_set {
            self.border_color = o.border_color;
            self.border_color_set = true;
        }
        if o.scale != 0 {
            self.scale = o.scale;
        }
        if o.bold != 0 {
            self.bold = o.bold;
        }
        if o.italic != 0 {
            self.italic = o.italic;
        }
        if o.underline != 0 {
            self.underline = o.underline;
        }
        if o.align != 0 {
            self.align = o.align;
        }
        if o.display != 0 {
            self.display = o.display;
        }
        if o.mt >= 0 {
            self.mt = o.mt;
        }
        if o.mb >= 0 {
            self.mb = o.mb;
        }
        if o.ml >= 0 {
            self.ml = o.ml;
        }
        if o.mr >= 0 {
            self.mr = o.mr;
        }
        if o.pt >= 0 {
            self.pt = o.pt;
        }
        if o.pb >= 0 {
            self.pb = o.pb;
        }
        if o.pl >= 0 {
            self.pl = o.pl;
        }
        if o.pr >= 0 {
            self.pr = o.pr;
        }
        if o.border >= 0 {
            self.border = o.border;
        }
        if o.border_left >= 0 {
            self.border_left = o.border_left;
        }
        if o.radius >= 0 {
            self.radius = o.radius;
        }
        if o.w_px > W_UNSET {
            self.w_px = o.w_px;
        }
        if o.w_pct >= 0 {
            self.w_pct = o.w_pct;
        }
        if o.h_px > W_UNSET {
            self.h_px = o.h_px;
        }
        if o.h_pct >= 0 {
            self.h_pct = o.h_pct;
        }
        if o.min_w >= 0 {
            self.min_w = o.min_w;
        }
        if o.max_w >= 0 {
            self.max_w = o.max_w;
        }
        if o.min_h >= 0 {
            self.min_h = o.min_h;
        }
        if o.max_h >= 0 {
            self.max_h = o.max_h;
        }
        if o.line_h >= 0 {
            self.line_h = o.line_h;
        }
        if o.flex_dir != 0 {
            self.flex_dir = o.flex_dir;
        }
        if o.justify != 0 {
            self.justify = o.justify;
        }
        if o.align_items != 0 {
            self.align_items = o.align_items;
        }
        if o.flex_grow > 0 {
            self.flex_grow = o.flex_grow;
        }
        if o.gap >= 0 {
            self.gap = o.gap;
        }
        if o.white_space != 0 {
            self.white_space = o.white_space;
        }
        if o.text_case != 0 {
            self.text_case = o.text_case;
        }
        if o.strike != 0 {
            self.strike = o.strike;
        }
        if o.letter_spacing != 0 {
            self.letter_spacing = o.letter_spacing;
        }
        if o.opacity != 0 {
            self.opacity = o.opacity;
        }
        if o.border_box != 0 {
            self.border_box = o.border_box;
        }
    }

    pub fn finalize(&mut self) {
        if !self.color_set {
            self.color = 0xdbe4f0;
            self.color_set = true;
        }
        if self.scale == 0 {
            self.scale = 1;
        }
        if self.bold == 0 {
            self.bold = 2;
        }
        if self.italic == 0 {
            self.italic = 2;
        }
        if self.underline == 0 {
            self.underline = 2;
        }
        if self.align == 0 {
            self.align = 1;
        }
        if self.display == 0 {
            self.display = DISPLAY_BLOCK;
        }
        if self.mt < 0 {
            self.mt = 0;
        }
        if self.mb < 0 {
            self.mb = 0;
        }
        if self.ml < 0 {
            self.ml = 0;
        }
        if self.mr < 0 {
            self.mr = 0;
        }
        if self.pt < 0 {
            self.pt = 0;
        }
        if self.pb < 0 {
            self.pb = 0;
        }
        if self.pl < 0 {
            self.pl = 0;
        }
        if self.pr < 0 {
            self.pr = 0;
        }
        if self.border < 0 {
            self.border = 0;
        }
        if self.border_left < 0 {
            self.border_left = 0;
        }
        if self.radius < 0 {
            self.radius = 0;
        }
        if self.w_px == W_UNSET {
            self.w_px = W_AUTO;
        }
        if self.h_px == W_UNSET {
            self.h_px = W_AUTO;
        }
        if self.w_pct < 0 {
            self.w_pct = 0;
        }
        if self.h_pct < 0 {
            self.h_pct = 0;
        }
        if self.min_w < 0 {
            self.min_w = 0;
        }
        if self.max_w < 0 {
            self.max_w = 0;
        }
        if self.min_h < 0 {
            self.min_h = 0;
        }
        if self.max_h < 0 {
            self.max_h = 0;
        }
        if self.line_h < 0 {
            self.line_h = 0;
        }
        if self.flex_dir == 0 {
            self.flex_dir = FLEX_ROW;
        }
        if self.justify == 0 {
            self.justify = 1;
        }
        if self.align_items == 0 {
            self.align_items = 1;
        }
        if self.gap < 0 {
            self.gap = 0;
        }
        if self.white_space == 0 {
            self.white_space = 1;
        }
        if self.opacity == 0 {
            // 0 unset means opaque; an explicit `opacity: 0` stores 1 so it
            // stays distinguishable from "not specified".
            self.alpha = 255;
        } else {
            // Percent encoded 1..=204 (<=80%) or 255 for a plain 0..=1
            // number already scaled by the parser.
            self.alpha = if self.opacity >= 255 {
                255
            } else {
                self.opacity.min(254)
            };
        }
    }

    #[inline]
    pub fn is_bold(&self) -> bool {
        self.bold == 1
    }

    #[inline]
    pub fn is_italic(&self) -> bool {
        self.italic == 1
    }

    #[inline]
    pub fn is_underline(&self) -> bool {
        self.underline == 1
    }

    #[inline]
    pub fn is_strike(&self) -> bool {
        self.strike == 1
    }

    #[inline]
    pub fn is_nowrap(&self) -> bool {
        self.white_space == 2
    }

    #[inline]
    pub fn is_pre(&self) -> bool {
        self.white_space == 3
    }

    #[inline]
    pub fn spacing_px(&self) -> i32 {
        (self.letter_spacing as i32) / 16
    }

    #[inline]
    pub fn is_none(&self) -> bool {
        self.display == DISPLAY_NONE
    }

    #[inline]
    pub fn is_inline(&self) -> bool {
        self.display == DISPLAY_INLINE || self.display == DISPLAY_INLINE_BLOCK
    }

    #[inline]
    pub fn is_flex(&self) -> bool {
        self.display == DISPLAY_FLEX
    }

    #[inline]
    pub fn is_block(&self) -> bool {
        self.display == DISPLAY_BLOCK || self.display == DISPLAY_FLEX
    }

    #[inline]
    pub fn has_width(&self) -> bool {
        self.w_px >= 0 || self.w_pct > 0
    }
}
