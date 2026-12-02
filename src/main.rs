//! qrxd2 -- Linux X11 QR file sender (Rust).
//!
//! Encodes a file as an ordered sequence of QR codes (QRXD protocol) and shows
//! them one at a time on a full-screen X11 window. QR codes are generated
//! lazily: only the frame currently displayed is ever in memory, so large
//! files use O(1) RAM regardless of size.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::time::{Duration, Instant};

use base64::Engine;
use clap::Parser;
use qrcode::QrCode;
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

const MAGIC: &[u8; 5] = b"QRXD\x01";
const CHUNK_SIZE: usize = 504; // payload bytes per data frame (matches qrxd)
const RATE_MIN_MS: u64 = 50;
const RATE_MAX_MS: u64 = 2000;

// keysyms
const XK_Q: u32 = 0x71;
const XK_SPACE: u32 = 0x20;
const XK_LEFT: u32 = 0xff51;
const XK_RIGHT: u32 = 0xff53;

#[derive(Parser)]
#[command(name = "qrxd2", about = "Encode a file as an ordered sequence of QR codes shown on screen")]
struct Args {
    /// Path to the file whose contents will be transmitted
    file: String,
    /// Milliseconds each QR code is displayed (default 2000; adjustable at runtime via slider)
    #[arg(long, default_value_t = 2000)]
    qr_time: u64,
    /// Module size in pixels for the generated QRs (default 8)
    #[arg(long, default_value_t = 8)]
    box_size: u32,
}

/// Streaming source of frame payloads. Frame 0 is the header; frame i>=1 is a
/// data chunk read on demand from disk (seek + up to CHUNK_SIZE bytes).
struct Frames {
    file: File,
    name: String,
    n_frames: u64, // including header
    size: u64,     // true file size in bytes
    crc: u32,      // crc32 of the whole file (verified by receiver)
}

impl Frames {
    fn open(path: &str) -> std::io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        let mut f = File::open(path)?;
        let mut crc = crc32fast::Hasher::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 { break; }
            crc.update(&buf[..n]);
        }
        let size = meta.len();
        let chunks = (size as usize + CHUNK_SIZE - 1) / CHUNK_SIZE;
        Ok(Self {
            file: f,
            name: path.to_string(),
            n_frames: chunks as u64 + 1,
            size,
            crc: crc.finalize(),
        })
    }

    /// Base64 payload of frame `index` (0 = header). Generated on demand.
    fn b64(&mut self, index: u64) -> std::io::Result<String> {
        let mut out = Vec::new();
        if index == 0 {
            let name_b = self.name.as_bytes();
            out.extend_from_slice(MAGIC);
            out.extend_from_slice(&(name_b.len() as u16).to_be_bytes());
            out.extend_from_slice(name_b);
            out.extend_from_slice(&self.size.to_be_bytes());
            out.extend_from_slice(&(self.n_frames - 1).to_be_bytes()); // n data frames
            out.extend_from_slice(&self.crc.to_be_bytes());
        } else {
            out.extend_from_slice(&(index as u32).to_be_bytes());
            self.file.seek(SeekFrom::Start((index - 1) * CHUNK_SIZE as u64))?;
            let mut chunk = vec![0u8; CHUNK_SIZE];
            // Short final chunk is fine: the receiver trims to file_size.
            let n = self.file.read(&mut chunk)?;
            out.extend_from_slice(&chunk[..n]);
        }
        Ok(base64::engine::general_purpose::STANDARD.encode(&out))
    }
}

/// Slider geometry (recomputed from window width when needed).
fn slider_x0() -> i32 { 180 }
fn slider_x1(width: i32) -> i32 { width - 24 }

struct App {
    conn: RustConnection,
    win: Window,
    gc: Gcontext,
    font_height: i32,
    name: String,
    frames: Frames,
    n_frames: u64,
    index: u64, // current frame (0 = header)
    paused: bool,
    rate_ms: u64,
    box_size: u32,
    width: i32,
    height: i32,
    depth: u8,
    next_tick: Option<Instant>,
    dirty: bool, // need to re-render the current frame
    dragging: bool,
}

impl App {
    fn render(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let b64 = self.frames.b64(self.index)?;
        let qr = QrCode::new(b64.as_bytes())?;
        let n = qr.width() as i32 + 8; // modules incl. quiet zone (border=4 both sides)

        let bar_h: i32 = 56; // bottom bar for slider
        let cell = self.box_size as i32;
        let n_px = n * cell;

        // Pixel buffer, white background. We use all-ones for white and
        // all-zeros for black so the result is correct regardless of the
        // visual's byte/mask ordering (BGRX vs RGBA).
        let w = self.width as usize;
        let h = self.height as usize;
        let mut buf = vec![0xFFu8; w * h * 4];

        let x0 = ((self.width - n_px) / 2).max(0);
        let y0 = (((self.height - bar_h) - n_px) / 2 + 16).max(0);
        for (y, row) in qr.to_colors().chunks_exact(n as usize).enumerate() {
            for (x, c) in row.iter().enumerate() {
                if *c == qrcode::Color::Dark {
                    let px = x0 + (x as i32) * cell;
                    let py = y0 + (y as i32) * cell;
                    for dy in 0..cell {
                        let base = ((py + dy) as usize) * w + px as usize;
                        for dx in 0..cell {
                            let p = (base + dx as usize) * 4;
                            buf[p] = 0; buf[p+1] = 0; buf[p+2] = 0; buf[p+3] = 0;
                        }
                    }
                }
            }
        }

        //println!("W: {w}, H: {h}");
        let pix = self.conn.generate_id()?;
        self.conn.create_pixmap(self.depth, pix, self.win, w as u16, h as u16)?;
        self.conn.put_image(ImageFormat::Z_PIXMAP, self.win, self.gc, w as u16, h as u16, 0, 0, 0, self.depth, &buf)?;
        self.conn.free_pixmap(pix)?;

        // Status line.
        let kind = if self.index == 0 { "header" } else { "chunk" };
        let status = format!(
            "{} | frame {} of {} ({}) | every {} ms",
            self.name, self.index + 1, self.n_frames, kind, self.rate_ms
        );
        let hint = if self.paused { "PAUSED -- space to resume" } else { "" };
        let full = if hint.is_empty() { status.clone() } else { format!("{status} | {hint}") };
        self.draw_text(8, 4 + self.font_height, &full);

        // Slider in the bottom bar: track with tick marks and a knob.
        let ty = self.height - bar_h / 2;
        let tx0 = slider_x0();
        let tx1 = slider_x1(self.width);
        let span = (tx1 - tx0).max(1);
        self.rect(tx0, ty - 1, span, 3); // track
        self.rect(tx0, ty - 6, 2, 12);   // min tick
        self.rect(tx1 - 2, ty - 6, 2, 12); // max tick
        let knob_x = tx0 + span * ((self.rate_ms - RATE_MIN_MS) as i32) / (RATE_MAX_MS - RATE_MIN_MS) as i32;
        self.rect(knob_x - 3, ty - 10, 7, 20); // knob
        let label = format!("rate: {} ms   [50..{}]", self.rate_ms, RATE_MAX_MS);
        self.draw_text(16, ty + self.font_height / 2, &label);

        // Push all pending drawing to the server; without this the window can
        // stay blank until an unrelated X event forces a flush.
        self.conn.flush()?;

        Ok(())
    }

    fn draw_text(&self, x: i32, y: i32, s: &str) {
        if let Err(e) = self.conn.image_text8(self.win, self.gc, x as i16, y as i16, s.as_bytes()) {
            eprintln!("qrxd2: image_text8 failed: {}", e);
        }
    }

    /// Fill a black rectangle.
    fn rect(&self, x: i32, y: i32, w: i32, h: i32) {
        let r = Rectangle { x: x as i16, y: y as i16, width: w as u16, height: h as u16 };
        if let Err(e) = self.conn.poly_fill_rectangle(self.win, self.gc, &[r]) {
            eprintln!("qrxd2: poly_fill_rectangle failed: {}", e);
        }
    }

    fn set_rate_from_x(&mut self, x: i32) {
        let tx0 = slider_x0();
        let tx1 = slider_x1(self.width);
        let span = (tx1 - tx0).max(1);
        let t = ((x - tx0).clamp(0, span) as u64 * (RATE_MAX_MS - RATE_MIN_MS)) / span as u64;
        if self.rate_ms != RATE_MIN_MS + t {
            self.dirty = true; // update slider knob
        }
        self.rate_ms = (RATE_MIN_MS + t).min(RATE_MAX_MS);
    }

    fn next_frame(&mut self) {
        if self.n_frames > 0 {
            self.index = (self.index + 1) % self.n_frames;
        }
        self.dirty = true;
    }

    fn prev_frame(&mut self) {
        if self.n_frames == 0 { return; }
        self.index = if self.index > 0 { self.index - 1 } else { self.n_frames - 1 }; // wrap to last data frame
        self.dirty = true;
    }

    fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        self.next_tick = None;
        if !self.paused { self.arm(); }
        self.dirty = true; // update status text
    }

    fn arm(&mut self) {
        if !self.paused {
            self.next_tick = Some(Instant::now() + Duration::from_millis(self.rate_ms));
        }
    }

    fn run(mut self, keymap: Vec<u32>, keysyms_per_key: u8, min_kc: u16) -> Result<(), Box<dyn std::error::Error>> {
        // Force on top (unmap+remap trick works without a WM).
        let _ = self.conn.unmap_window(self.win);
        let _ = self.conn.map_window(self.win);

        loop {
            // Playback tick.
            if !self.paused {
                match self.next_tick {
                    Some(t) if Instant::now() >= t => {
                        self.next_frame();
                        self.arm();
                    }
                    None => self.arm(),
                    _ => {}
                }
            }

            if self.dirty && (self.width > 0 && self.height > 0) {
                self.render()?;
                self.dirty = false;
            }

            match self.conn.poll_for_event()? {
                Some(ev) => match ev {
                    Event::KeyPress(e) => {
                        let kc = e.detail as u16;
                        if (kc as usize) >= min_kc as usize {
                            let base = (kc as usize - min_kc as usize) * keysyms_per_key as usize;
                            for k in keymap[base..(base + keysyms_per_key as usize).min(keymap.len())].iter() {
                                if *k == XK_Q { return Ok(()); }
                                else if *k == XK_SPACE { self.toggle_pause(); break; }
                                else if *k == XK_LEFT { self.prev_frame(); }
                                else if *k == XK_RIGHT { self.next_frame(); }
                            }
                        }
                    }
                    Event::ButtonPress(e) => {
                        let in_slider = e.event_y as i32 >= self.height - 56; // bottom bar
                        if in_slider && matches!(e.detail, 1 | 2) {
                            self.set_rate_from_x(e.event_x as i32);
                            self.dragging = true;
                        }
                    }
                    Event::ButtonRelease(_) => self.dragging = false,
                    Event::MotionNotify(e) if self.dragging => self.set_rate_from_x(e.event_x as i32),
                    Event::ConfigureNotify(e) => {
                        if e.width as i32 != self.width || e.height as i32 != self.height {
                            self.width = e.width as i32;
                            self.height = e.height as i32;
                            self.dirty = true;
                        }
                    }
                    Event::Expose(_) => {
                        self.dirty = true;
                    }
                    _ => {}
                },
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }
}

fn main() {
    let args = Args::parse();

    let (conn, screen_num) = RustConnection::connect(None).expect("cannot connect to X11");
    let scr = &conn.setup().roots[screen_num];
    let root = scr.root;
    let depth = scr.root_depth;
    let sw = 2560;//scr.width_in_pixels as i32;
    let sh = 1440;//scr.height_in_pixels as i32;

    let frames = match Frames::open(&args.file) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("qrxd2: cannot read {}: {}", args.file, e);
            std::process::exit(1);
        }
    };
    let n_frames = frames.n_frames;
    let rate_ms = args.qr_time.clamp(RATE_MIN_MS, RATE_MAX_MS);
    eprintln!("qrxd2: {} -> {} QR frame(s), {} ms each", args.file, n_frames, rate_ms);

    // Full-screen window over the root.
    let win = match conn.generate_id() { Ok(id) => id, Err(e) => panic!("id allocator: {}", e) };
    if let Err(e) = conn.create_window(
        depth, win, root, 0, 0, sw as u16, sh as u16, 0,
        WindowClass::INPUT_OUTPUT, scr.root_visual,
        &CreateWindowAux {
            event_mask: Some(EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::EXPOSURE
                | EventMask::STRUCTURE_NOTIFY | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION),
            ..Default::default()
        },
    ) {
        eprintln!("qrxd2: create_window failed: {}", e);
        std::process::exit(1);
    }

    // _NET_WM_STATE = [_NET_WM_STATE_FULLSCREEN] so a WM honors fullscreen.
    let net_wm_state = conn.intern_atom(false, b"_NET_WM_STATE").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
    if let Some(atom) = net_wm_state {
        let full_atom = conn.intern_atom(true, b"_NET_WM_STATE_FULLSCREEN").ok().and_then(|c| c.reply().ok()).map(|r| r.atom);
        if let Some(full) = full_atom {
            let _ = conn.change_property(PropMode::REPLACE, win, atom, AtomEnum::ATOM, 32, 1, &full.to_ne_bytes());
        }
    }

    // WM_PROTOCOLS with WM_DELETE_WINDOW so a WM can close us too.
    let wm = conn.intern_atom(false, b"WM_PROTOCOLS").ok().and_then(|c| c.reply().ok());
    let del = conn.intern_atom(true, b"WM_DELETE_WINDOW").ok().and_then(|c| c.reply().ok());
    if let (Some(wm), Some(del)) = (wm, del) {
        let data: Vec<u8> = wm.atom.to_ne_bytes().iter().chain(&del.atom.to_ne_bytes()).copied().collect();
        let _ = conn.change_property(PropMode::REPLACE, win, wm.atom, AtomEnum::ATOM, 32, (data.len() / 4) as u32, &data);
    }

    // Load a core font (best effort).
    let font = conn.generate_id().expect("font id");
    if let Err(e) = conn.open_font(font, b"fixed") {
        eprintln!("qrxd2: cannot open X font 'fixed': {}", e);
        std::process::exit(1);
    }
    let font_height: i32 = match conn.query_font(font).ok().and_then(|c| c.reply().ok()) {
        Some(q) => (q.font_ascent - q.font_descent).max(8) as i32,
        None => 14, // fallback if metrics unavailable
    };

    // GC: black foreground for lines/text; white background for text.
    let gc = conn.generate_id().expect("gc id");
    if let Err(e) = conn.create_gc(
        gc, win,
        &CreateGCAux {
            foreground: Some(0x000000),
            background: Some(0xFFFFFF),
            font: Some(font),
            ..Default::default()
        },
    ) {
        eprintln!("qrxd2: create_gc failed: {}", e);
        std::process::exit(1);
    }

    // Keyboard mapping for keysym lookup.
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let keymap: (Vec<u32>, u8) = match conn.get_keyboard_mapping(min_kc, max_kc - min_kc + 1).ok().and_then(|c| c.reply().ok()) {
        Some(r) => (r.keysyms, r.keysyms_per_keycode),
        None => { eprintln!("qrxd2: get_keyboard_mapping failed"); std::process::exit(1); }
    };

    let app = App {
        conn, win, gc, font_height,
        name: args.file.clone(),
        frames, n_frames,
        index: 0,
        paused: true, // start paused per spec
        rate_ms,
        box_size: args.box_size.max(1),
        width: sw, height: sh,
        depth,
        next_tick: None,
        dirty: true,
        dragging: false,
    };

    if let Err(e) = app.run(keymap.0, keymap.1, min_kc.into()) {
        eprintln!("qrxd2: error: {}", e);
        std::process::exit(1);
    }
}
