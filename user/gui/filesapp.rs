// Files application: directory browser with a text preview.

use crate::gfx;
use crate::sys;
use crate::theme;
use crate::util::{self, Buf};
use crate::Dirent;

pub const MAX_ENTRIES: usize = 48;
pub const PREVIEW_MAX: usize = 4096;

pub struct Files {
    path: [u8; 512],
    plen: usize,
    /// 48 v2 `Dirent`s is 13 KiB and this struct is a long-lived desktop
    /// object, not a per-frame stack allocation.
    entries: [Dirent; MAX_ENTRIES],
    n: usize,
    sel: i32,
    top: usize,
    preview: [u8; PREVIEW_MAX],
    preview_len: usize,
    preview_name: [u8; 256],
    preview_name_len: usize,
    preview_off: usize,
    mode_preview: bool,
    rename_mode: bool,
    rename_buf: [u8; 256],
    rename_len: usize,
    pub dirty: bool,
    err: bool,
    err_msg: [u8; 80],
    err_len: usize,
    rows_hint: usize,
    preview_w: i32,
}

impl Files {
    pub const fn new() -> Self {
        Files {
            path: [0; 512],
            plen: 1,
            entries: [Dirent::zeroed(); MAX_ENTRIES],
            n: 0,
            sel: -1,
            top: 0,
            preview: [0; PREVIEW_MAX],
            preview_len: 0,
            preview_name: [0; 256],
            preview_name_len: 0,
            preview_off: 0,
            mode_preview: false,
            rename_mode: false,
            rename_buf: [0; 256],
            rename_len: 0,
            dirty: false,
            err: false,
            err_msg: [0; 80],
            err_len: 0,
            rows_hint: 10,
            preview_w: 400,
        }
    }

    pub fn boot(&mut self) {
        self.path[0] = b'/';
        self.plen = 1;
        self.load(b"/");
    }

    fn set_err(&mut self, msg: &[u8]) {
        let n = msg.len().min(self.err_msg.len());
        self.err_msg[..n].copy_from_slice(&msg[..n]);
        self.err_len = n;
        self.err = true;
    }

    fn load(&mut self, path: &[u8]) {
        let n = crate::readdir(path, &mut self.entries);
        if n < 0 {
            self.set_err(b"cannot open directory");
            self.n = 0;
            self.sel = -1;
            self.dirty = true;
            return;
        }
        self.n = (n as usize).min(MAX_ENTRIES);
        self.plen = path.len().min(self.path.len());
        self.path[..self.plen].copy_from_slice(&path[..self.plen]);
        self.err = false;
        self.mode_preview = false;
        self.rename_mode = false;
        self.rename_len = 0;
        self.sel = if self.n > 0 { 0 } else { -1 };
        self.top = 0;
        self.sort();
        self.dirty = true;
    }

    fn sort(&mut self) {
        // directories first, then alphabetical (insertion sort, tiny n)
        for i in 1..self.n {
            let mut j = i;
            while j > 0 && self.less(&self.entries[j], &self.entries[j - 1]) {
                self.entries.swap(j, j - 1);
                j -= 1;
            }
        }
    }

    fn less(&self, a: &Dirent, b: &Dirent) -> bool {
        let ad = a.is_dir();
        let bd = b.is_dir();
        if ad != bd {
            return ad;
        }
        let an = a.name_bytes();
        let bn = b.name_bytes();
        let n = an.len().min(bn.len());
        for i in 0..n {
            let x = an[i].to_ascii_lowercase();
            let y = bn[i].to_ascii_lowercase();
            if x != y {
                return x < y;
            }
        }
        an.len() < bn.len()
    }

    fn entry_count(&self) -> usize {
        self.n + if self.plen > 1 { 1 } else { 0 }
    }

    /// Index 0 is ".." when not at root; otherwise entries[i].
    fn name_at(&self, i: usize) -> (&[u8], bool, u64) {
        let off = if self.plen > 1 { 1 } else { 0 };
        if off == 1 && i == 0 {
            return (b"..", true, 0);
        }
        let e = &self.entries[i - off];
        (e.name_bytes(), e.is_dir(), e.size)
    }

    pub fn key(&mut self, code: u8) -> bool {
        if self.rename_mode {
            match code {
                0x1b => {
                    self.rename_mode = false;
                    self.dirty = true;
                }
                0x0d => self.commit_rename(),
                0x08 => {
                    if self.rename_len > 0 {
                        self.rename_len -= 1;
                    }
                    self.dirty = true;
                }
                0x20..=0x7e => {
                    if self.rename_len < self.rename_buf.len() - 1 {
                        self.rename_buf[self.rename_len] = code;
                        self.rename_len += 1;
                        self.dirty = true;
                    }
                }
                _ => {}
            }
            return true;
        }
        if self.mode_preview {
            match code {
                0x1b => {
                    self.mode_preview = false;
                    self.dirty = true;
                    return true;
                }
                0x80 => {
                    self.preview_off = self.preview_off.saturating_sub(1);
                    self.dirty = true;
                    return true;
                }
                0x81 => {
                    let max = (self.preview_lines() as usize).saturating_sub(self.rows_hint);
                    self.preview_off = (self.preview_off + 1).min(max);
                    self.dirty = true;
                    return true;
                }
                _ => return false,
            }
        }
        let cnt = self.entry_count();
        if (code == b'r' || code == b'R') && self.sel >= 0 {
            self.begin_rename();
            return true;
        }
        match code {
            0x80 => {
                if cnt > 0 {
                    self.sel = (self.sel - 1).max(0);
                    self.ensure_visible();
                    self.dirty = true;
                }
                true
            }
            0x81 => {
                if cnt > 0 {
                    self.sel = (self.sel + 1).min(cnt as i32 - 1);
                    self.ensure_visible();
                    self.dirty = true;
                }
                true
            }
            0x0d => {
                if self.sel >= 0 {
                    self.activate(self.sel as usize);
                }
                true
            }
            _ => false,
        }
    }

    fn begin_rename(&mut self) {
        let (name, _, _) = self.name_at(self.sel as usize);
        if name == b".." || name.is_empty() {
            return;
        }
        // A legal directory entry may be 255 bytes; the old 64-byte copy
        // silently shortened a long name before the rename reached the VFS.
        let n = name.len().min(self.rename_buf.len() - 1);
        let mut tmp = [0u8; 256];
        tmp[..n].copy_from_slice(&name[..n]);
        self.rename_buf[..n].copy_from_slice(&tmp[..n]);
        self.rename_buf[n] = 0;
        self.rename_len = n;
        self.rename_mode = true;
        self.err = false;
        self.dirty = true;
    }

    fn commit_rename(&mut self) {
        self.rename_mode = false;
        self.dirty = true;
        if self.rename_len == 0
            || self.rename_buf[..self.rename_len].contains(&b'/')
            || &self.rename_buf[..self.rename_len] == b"."
            || &self.rename_buf[..self.rename_len] == b".."
        {
            self.set_err(b"invalid name");
            return;
        }
        let (name, _, _) = self.name_at(self.sel as usize);
        if name == b".." {
            self.set_err(b"cannot rename ..");
            return;
        }
        let mut oldname = [0u8; 256];
        let on = name.len().min(oldname.len() - 1);
        oldname[..on].copy_from_slice(&name[..on]);
        let mut oldp = [0u8; 512];
        let mut newp = [0u8; 512];
        let oldn = self.join(&oldname[..on], &mut oldp);
        let newn = self.join(&self.rename_buf[..self.rename_len], &mut newp);
        let mut dir = [0u8; 512];
        let dlen = self.plen.min(dir.len());
        dir[..dlen].copy_from_slice(&self.path[..dlen]);
        let rc = crate::rename(&oldp[..oldn], &newp[..newn]);
        crate::write_all(1, b"[gui] rename ");
        crate::write_all(1, &oldp[..oldn]);
        crate::write_all(1, b" -> ");
        crate::write_all(1, &newp[..newn]);
        let mut b = Buf::<24>::new();
        b.push_str(" rc=");
        b.i64(rc as i64);
        b.push(b'\n');
        crate::write_all(1, b.as_bytes());
        if rc == 0 {
            self.load(&dir[..dlen]);
        } else {
            self.set_err(b"rename failed");
        }
    }

    fn ensure_visible(&mut self) {
        let rows = self.rows_hint.max(1);
        let sel = self.sel.max(0) as usize;
        if sel < self.top {
            self.top = sel;
        } else if sel >= self.top + rows {
            self.top = sel + 1 - rows;
        }
    }

    fn activate(&mut self, idx: usize) {
        let (name, is_dir, _) = self.name_at(idx);
        let mut nm = [0u8; 256];
        let n = name.len().min(nm.len() - 1);
        nm[..n].copy_from_slice(&name[..n]);
        if is_dir {
            if n == 2 && &nm[..2] == b".." {
                self.go_parent();
            } else {
                let mut p = [0u8; 512];
                let plen = self.join(&nm[..n], &mut p);
                self.load(&p[..plen]);
            }
        } else {
            self.open_preview(&nm[..n]);
        }
    }

    fn go_parent(&mut self) {
        if self.plen <= 1 {
            return;
        }
        let mut end = self.plen - 1;
        while end > 0 && self.path[end - 1] != b'/' {
            end -= 1;
        }
        if end == 0 {
            end = 1;
        }
        let mut p = [0u8; 512];
        p[..end].copy_from_slice(&self.path[..end]);
        self.load(&p[..end]);
    }

    fn join(&self, name: &[u8], out: &mut [u8; 512]) -> usize {
        let mut n = self.plen;
        if n == 0 {
            out[0] = b'/';
            n = 1;
        } else {
            out[..n].copy_from_slice(&self.path[..n]);
        }
        if n > 1 && out[n - 1] != b'/' {
            if n < out.len() {
                out[n] = b'/';
                n += 1;
            }
        }
        for &b in name {
            if n >= out.len() {
                break;
            }
            out[n] = b;
            n += 1;
        }
        n
    }

    fn open_preview(&mut self, name: &[u8]) {
        let mut p = [0u8; 512];
        let plen = self.join(name, &mut p);
        let r = sys::read_file(&p[..plen], &mut self.preview);
        if r < 0 {
            self.set_err(b"cannot open file");
            return;
        }
        let total = r as usize;
        self.preview_len = total;
        self.preview_off = 0;
        self.preview_name_len = name.len().min(self.preview_name.len() - 1);
        self.preview_name[..self.preview_name_len]
            .copy_from_slice(&name[..self.preview_name_len]);
        self.mode_preview = true;
        self.err = false;
        self.dirty = true;

        // Debug channel for the automated GUI test: announce the file that was
        // actually opened and read, with its byte count.
        crate::write_all(1, b"[gui] preview ");
        crate::write_all(1, &p[..plen]);
        let mut b = Buf::<32>::new();
        b.push_str(" ");
        b.u64(total as u64);
        b.push_str(" bytes\n");
        crate::write_all(1, b.as_bytes());
    }

    fn preview_lines(&self) -> i32 {
        self.preview_visual_lines() as i32
    }

    // -----------------------------------------------------------------------
    // drawing
    // -----------------------------------------------------------------------

    pub fn draw(&mut self, x: i32, y: i32, w: i32, h: i32, focused: bool, mx: i32, my: i32) {
        gfx::fill_rect(x, y, w, h, gfx::pack(theme::WINDOW_BG));

        // breadcrumb header
        let head_h = 34;
        gfx::fill_rect(x, y, w, head_h, gfx::pack(0x171c27));
        gfx::hline(x, y + head_h - 1, w, gfx::pack(0x262d3b));
        // folder icon
        draw_folder(x + 12, y + 9, 16, theme::ACCENT);
        let mut title = Buf::<160>::new();
        if self.mode_preview {
            title.push_str("/");
            if self.plen > 1 {
                title.push_bytes(&self.path[1..self.plen]);
                title.push(b'/');
            }
            title.push_bytes(&self.preview_name[..self.preview_name_len]);
        } else {
            title.push_bytes(&self.path[..self.plen]);
        }
        gfx::text_clip(x + 36, y + 9, title.as_bytes(), gfx::pack(theme::INK), w - 48, 1);

        if self.err {
            gfx::text(x + 16, y + head_h + 16, b"error:", gfx::pack(theme::RED), 1);
            gfx::text(x + 16, y + head_h + 36, &self.err_msg[..self.err_len], gfx::pack(theme::INK_MUTED), 1);
            return;
        }

        if self.mode_preview {
            self.draw_preview(x, y + head_h, w, h - head_h);
            return;
        }

        // list area
        let list_top = y + head_h + 6;
        let row_h = 24;
        let rows = ((h - head_h - 40) / row_h).max(1) as usize;
        self.rows_hint = rows;
        let cnt = self.entry_count();
        if self.sel < 0 && cnt > 0 {
            self.sel = 0;
        }
        if self.sel >= cnt as i32 {
            self.sel = cnt as i32 - 1;
        }
        self.ensure_visible();
        let off = if self.plen > 1 { 1 } else { 0 };
        for vis in 0..rows {
            let idx = self.top + vis;
            if idx >= cnt {
                break;
            }
            let ry = list_top + vis as i32 * row_h;
            let sel = idx as i32 == self.sel;
            let hover = my >= ry && my < ry + row_h && mx >= x && mx < x + w;
            if sel {
                gfx::fill_round(x + 6, ry, w - 12, row_h - 2, 5, gfx::pack(theme::ROW_SEL));
            } else if hover {
                gfx::fill_round(x + 6, ry, w - 12, row_h - 2, 5, gfx::pack(theme::ROW_HOVER));
            }
            let (name, is_dir, size) = self.name_at(idx);
            let ix = x + 16;
            if is_dir {
                draw_folder(ix, ry + 5, 14, theme::ACCENT);
            } else {
                draw_file(ix, ry + 5, 14, theme::INK_MUTED);
            }
            gfx::text_clip(ix + 24, ry + 5, name, gfx::pack(if is_dir { theme::INK } else { theme::INK_MUTED }), w - 150, 1);
            let mut szb = Buf::<24>::new();
            if is_dir {
                szb.push_str("<dir>");
            } else {
                let s = util::size_str(size);
                szb.push_str(s.as_str());
            }
            let sw = gfx::text_len(szb.as_bytes(), 1);
            gfx::text(x + w - sw - 16, ry + 5, szb.as_bytes(), gfx::pack(theme::INK_FAINT), 1);
        }

        // footer
        let fy = y + h - 26;
        gfx::hline(x, fy - 1, w, gfx::pack(0x232a37));
        let mut foot = Buf::<96>::new();
        foot.push_str(if self.n == 1 { "1 item" } else { "" });
        if self.n != 1 {
            foot.u64(self.n as u64);
            foot.push_str(" items");
        }
        foot.push_str("   -   click to open   r rename");
        gfx::text(x + 12, fy + 3, foot.as_bytes(), gfx::pack(theme::INK_FAINT), 1);
        if self.rename_mode {
            let fy = y + h - 26;
            gfx::fill_rect(x, fy - 1, w, 26, gfx::pack(0x171c27));
            gfx::text(x + 12, fy + 3, b"rename:", gfx::pack(theme::ACCENT), 1);
            let tx = x + 12 + gfx::text_len(b"rename:", 1) + 8;
            let name = &self.rename_buf[..self.rename_len];
            gfx::text_clip(tx, fy + 3, name, gfx::pack(theme::INK), w - (tx - x) - 16, 1);
            let cw = gfx::text_len(name, 1);
            gfx::fill_rect(tx + cw + 1, fy + 2, 1, 12, gfx::pack(theme::ACCENT));
        }
        let _ = off;
        let _ = focused;
    }

    /// Physical (wrapped) line count for the current preview width.
    fn preview_visual_lines(&self) -> usize {
        let cols = self.preview_cols();
        let mut lines = 1usize;
        let mut col = 0usize;
        for &b in &self.preview[..self.preview_len] {
            if b == b'\n' {
                lines += 1;
                col = 0;
            } else {
                if col == cols {
                    lines += 1;
                    col = 0;
                }
                col += 1;
            }
        }
        lines
    }

    fn preview_cols(&self) -> usize {
        ((self.preview_w - 30) / 8).max(8) as usize
    }

    fn draw_preview(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.preview_w = w;
        // Header: a Back button plus the file name and size.
        let head_h = 30;
        let back_w = 66;
        gfx::fill_round(x + 8, y + 4, back_w, 22, 6, gfx::pack(0x232a37));
        gfx::text(x + 18, y + 7, b"< back", gfx::pack(theme::INK_MUTED), 1);
        let mut hdr = Buf::<96>::new();
        hdr.push_bytes(&self.preview_name[..self.preview_name_len]);
        hdr.push_str("   ");
        let sz = util::size_str(self.preview_len as u64);
        hdr.push_str(sz.as_str());
        gfx::text_clip(x + back_w + 20, y + 7, hdr.as_bytes(), gfx::pack(theme::INK), w - back_w - 28, 1);
        gfx::hline(x, y + head_h - 1, w, gfx::pack(0x262d3b));

        let body_y = y + head_h + 6;
        let foot_h = 22;
        let rows = ((h - head_h - foot_h - 12) / 16).max(1) as usize;
        self.rows_hint = rows;
        let total = self.preview_visual_lines();
        let max_off = total.saturating_sub(rows);
        if self.preview_off > max_off {
            self.preview_off = max_off;
        }
        let px = x + 12;
        let cols = self.preview_cols();

        // Walk the text, wrapping exactly like preview_visual_lines().
        let mut line = 0usize;
        let mut col = 0usize;
        let mut vis = 0usize;
        let mut cursor_x = px;
        let mut cursor_y = body_y;
        for i in 0..=self.preview_len {
            let at_end = i == self.preview_len;
            let b = if at_end { b'\n' } else { self.preview[i] };
            if b == b'\n' || col == cols {
                if line >= self.preview_off {
                    vis += 1;
                    if vis > rows {
                        break;
                    }
                }
                line += 1;
                col = 0;
                cursor_x = px;
                cursor_y = body_y + (line - self.preview_off) as i32 * 16;
                if b == b'\n' {
                    continue;
                }
            }
            if line >= self.preview_off && vis < rows && !at_end {
                let ch = if (0x20..=0x7e).contains(&b) {
                    b
                } else if b == b'\t' {
                    b' '
                } else {
                    b'.'
                };
                gfx::glyph(cursor_x, cursor_y, ch, gfx::pack(theme::TERM_TEXT), 1);
            }
            cursor_x += 8;
            col += 1;
        }

        // Footer
        let fy = y + h - foot_h;
        gfx::hline(x, fy, w, gfx::pack(0x232a37));
        let mut foot = Buf::<96>::new();
        foot.push_str("lines ");
        foot.u64(total as u64);
        foot.push_str("   -   arrows scroll, Esc back");
        gfx::text_clip(x + 12, fy + 3, foot.as_bytes(), gfx::pack(theme::INK_FAINT), w - 24, 1);

        if max_off > 0 {
            let track_y = body_y;
            let track_h = (fy - 6 - track_y).max(20);
            let th = (track_h * rows as i32 / total.max(1) as i32).max(16);
            let ty = track_y + (track_h - th) * self.preview_off as i32 / max_off as i32;
            gfx::fill_rect(x + w - 10, track_y, 4, track_h, gfx::pack(0x1c2230));
            gfx::fill_round(x + w - 10, ty, 4, th, 2, gfx::pack(theme::ACCENT_LO));
        }
    }

    // -----------------------------------------------------------------------
    // clicks
    // -----------------------------------------------------------------------

    pub fn click(&mut self, lx: i32, ly: i32, w: i32, h: i32) {
        let head_h = 34;
        if self.mode_preview {
            if ly < 0 {
                return;
            }
            // Back button (top-left) or the breadcrumb row leaves preview mode.
            if ly < 30 {
                self.mode_preview = false;
                self.dirty = true;
                return;
            }
            let body_top = 30 + 6;
            let body_bot = h - 22;
            let rows = ((h - 30 - 22 - 12) / 16).max(1);
            let max_off = (self.preview_lines() - rows).max(0) as usize;
            if lx > w - 20 && ly >= body_top && ly < body_bot {
                let frac = (ly - body_top) as i64 * 1000 / (body_bot - body_top).max(1) as i64;
                self.preview_off = (max_off as i64 * frac / 1000) as usize;
                self.dirty = true;
                return;
            }
            if ly >= body_bot {
                self.mode_preview = false;
                self.dirty = true;
            }
            return;
        }
        if ly < head_h {
            if lx < 30 && self.plen > 1 {
                self.go_parent();
            }
            return;
        }
        let list_top = head_h + 6;
        let row_h = 24;
        let rel = ly - list_top;
        if rel < 0 {
            return;
        }
        let idx = self.top + (rel / row_h) as usize;
        if idx < self.entry_count() {
            self.sel = idx as i32;
            let off = if self.plen > 1 { 1 } else { 0 };
            let is_dir = {
                let e = &self.entries[idx.saturating_sub(off)];
                let _ = e;
                let (_, d, _) = self.name_at(idx);
                d
            };
            if is_dir {
                self.activate(idx);
            } else {
                // first click selects, second click (same row) previews
                self.activate(idx);
            }
            self.dirty = true;
        }
    }

    pub fn click_back(&mut self) {
        self.mode_preview = false;
        self.dirty = true;
    }

    pub fn path_bytes(&self) -> &[u8] {
        &self.path[..self.plen]
    }
}

pub fn draw_folder(x: i32, y: i32, s: i32, color: u32) {
    let c = gfx::pack(color);
    let c2 = gfx::pack(gfx::shade(color, -30) & 0xffffff);
    gfx::fill_round(x, y + s / 5, s, s - s / 5, 2, c2);
    gfx::fill_rect(x + 1, y + s / 8, s / 2, s / 4, c2);
    gfx::fill_rect(x + 1, y + s / 3, s - 2, s - s / 3 - 1, c);
    gfx::hline(x + 1, y + s / 3, s - 2, gfx::pack(gfx::shade(color, 35) & 0xffffff));
}

pub fn draw_file(x: i32, y: i32, s: i32, color: u32) {
    let c = gfx::pack(color);
    gfx::fill_round(x + s / 6, y, s - s / 3, s, 2, c);
    // folded corner
    let paper = gfx::pack(theme::WINDOW_BG);
    gfx::fill_rect(x + s - s / 6 - s / 3, y, s / 3, s / 5, paper);
    for i in 0..3 {
        gfx::hline(x + s / 6 + 2, y + s / 2 + i * 3, s / 2, paper);
    }
}
