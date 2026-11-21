// Visual theme: palette and layout constants.  Colours are RGB; gfx::pack()
// converts them to the framebuffer's native format.

pub const TOPBAR_H: i32 = 40;
pub const TASKBAR_H: i32 = 48;
pub const TITLE_H: i32 = 30;

// brand
pub const ACCENT: u32 = 0xe8a33d; // ferrum amber
pub const ACCENT_HI: u32 = 0xf7c46b;
pub const ACCENT_LO: u32 = 0xb37521;
pub const BLUE: u32 = 0x5aa9e6;
pub const GREEN: u32 = 0x7ec699;
pub const RED: u32 = 0xe0685f;

// surfaces
pub const TOPBAR: u32 = 0x0e1118;
pub const TOPBAR_LINE: u32 = 0x2b3241;
pub const TASKBAR_TOP: u32 = 0x151a24;
pub const TASKBAR_BOT: u32 = 0x0d1118;
pub const TASKBAR_LINE: u32 = 0x2e3646;
pub const TASKBAR_ITEM: u32 = 0x1a202c;
pub const TASKBAR_ITEM_ON: u32 = 0x2d2619;
pub const TASKBAR_HOVER: u32 = 0x222a38;
pub const PANEL_TOP: u32 = 0x1b2130;
pub const PANEL_BOT: u32 = 0x141925;
pub const PANEL_LINE: u32 = 0x333b4c;
pub const WINDOW_BG: u32 = 0x121620;
pub const TITLE_ON: u32 = 0x2a3140;
pub const TITLE_ON_LO: u32 = 0x1e2431;
pub const TITLE_OFF: u32 = 0x171c26;
pub const TITLE_LINE: u32 = 0x3a4356;

// workspace chips / menus
pub const WS_ON: u32 = 0xe8a33d;
pub const WS_OFF: u32 = 0x252c3a;
pub const WS_HOVER: u32 = 0x333c4e;
pub const MENU_BG: u32 = 0x171c26;
pub const MENU_LINE: u32 = 0x3a4356;
pub const MENU_HOVER: u32 = 0x2b3445;
pub const MENU_HEAD: u32 = 0x11151d;

// ink
pub const INK: u32 = 0xe8edf7;
pub const INK_MUTED: u32 = 0x9aa4b8;
pub const INK_FAINT: u32 = 0x626c80;
pub const INK_DIM: u32 = 0x454e60;

// terminal
pub const TERM_BG: u32 = 0x0b0e14;
pub const TERM_TEXT: u32 = 0xcfd6e4;
pub const TERM_PROMPT: u32 = 0xe8a33d;
pub const TERM_OK: u32 = 0x7ec699;
pub const TERM_ERR: u32 = 0xe0685f;
pub const TERM_DIM: u32 = 0x7c869b;
pub const TERM_HEAD: u32 = 0x8ec7ff;
pub const CARET: u32 = 0xf2b45c;

// misc
pub const ROW_HOVER: u32 = 0x1d2532;
pub const ROW_SEL: u32 = 0x2a3447;
pub const CHIP: u32 = 0x1a1f2b;
