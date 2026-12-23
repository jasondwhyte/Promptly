//! The emulator: bytes in, frames out.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Grid, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionRange, SelectionType};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::search::{RegexIter, RegexSearch};
use alacritty_terminal::term::{Config, Term, TermDamage, TermMode};
use alacritty_terminal::vte::ansi::{self, Processor, Timeout};
use memchr::memmem;

use crate::frame::{self, CursorShape, CursorState, Frame, RowUpdate};
use crate::guard::{clean_title, Guard, MAX_MARKS};
use crate::palette::{dim, mix, pack, unpack, Palette, Rgb};
use crate::TermSize;

/// Things the program running in the terminal asked for that the session or
/// the UI must act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmulatorEvent {
    /// The terminal wants these bytes written back to the program (replies to
    /// queries such as cursor position or colour requests).
    PtyWrite(Vec<u8>),
    Title(Option<String>),
    Bell,
    /// OSC 52: the program asked to put this text on the clipboard.
    ClipboardStore(String),
    /// The program asked the terminal to exit.
    Exit,
}

/// How a selection grows from its anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectKind {
    /// Cell by cell, the usual drag.
    Simple,
    /// Whole words, a double click.
    Word,
    /// Whole lines, a triple click.
    Line,
    /// A rectangle, for columns of text.
    Block,
}

fn side(right: bool) -> Side {
    if right {
        Side::Right
    } else {
        Side::Left
    }
}

/// Where the focused search match sits, for the "3 of 12" in the search
/// bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchHit {
    /// 1-based position of the focused match among all matches, oldest
    /// first.
    pub index: u32,
    pub total: u32,
    /// Viewport row of the focused match after scrolling it into view.
    pub line: i32,
}

/// An active search: the compiled query, and whether the selection is the
/// match the person is on.
struct Search {
    grid: RegexSearch,
    row: regex::Regex,
    focused: bool,
}

/// Lines of scrollback a terminal keeps unless told otherwise.
pub const DEFAULT_SCROLLBACK: usize = 10_000;

/// The most scrollback a terminal may keep. Each line costs a row of cells,
/// so this bounds the memory one busy session can take.
pub const MAX_SCROLLBACK: usize = 100_000;

#[derive(Clone, Default)]
struct Listener(Arc<Mutex<Vec<Event>>>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
}

/// A link under a cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub uri: String,
    /// An OSC 8 hyperlink whose text on screen is not its address, so
    /// where it goes must be shown before it is opened.
    pub hidden: bool,
}

/// What [`Emulator::work`] got done.
#[derive(Debug, Default)]
pub struct Progress {
    /// What the program asked for.
    pub events: Vec<EmulatorEvent>,
    /// There is output left to work through.
    pub more: bool,
}

/// How a synchronized update starts and ends (DEC mode 2026).
const SYNC_START: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";

/// How long an update may hold back output, and how much of it.
const SYNC_TIMEOUT: Duration = Duration::from_millis(150);
const SYNC_MAX: usize = 2 * 1024 * 1024;

/// How much output is parsed between two looks at the clock. A few bytes
/// can ask for a whole screen of work, so it is little.
const STEP: usize = 256;

/// Tells the parser never to hold output back itself: it would work through
/// all of it in one go, however long that takes. See [`Emulator::ready`].
#[derive(Default)]
struct NeverHold;

impl Timeout for NeverHold {
    fn set_timeout(&mut self, _: Duration) {}
    fn clear_timeout(&mut self) {}
    fn pending_timeout(&self) -> bool {
        false
    }
}

pub struct Emulator {
    term: Term<Listener>,
    parser: Processor<NeverHold>,
    guard: Guard,
    /// Output on its way to the parser: parsed up to `parsed`, and free to
    /// be parsed up to `ready`.
    output: Vec<u8>,
    parsed: usize,
    ready: usize,
    /// When the synchronized update in progress is given up on.
    sync_until: Option<Instant>,
    events: Listener,
    palette: Palette,
    size: TermSize,
    title: Option<String>,
    bell: bool,
    /// Set after a palette change or resize so the next frame is complete.
    force_full: bool,
    /// The selection as of the last frame, so rows it left are repainted.
    last_selection: Option<SelectionRange>,
    /// Which rows of the last frame went on in the next one.
    last_wraps: Vec<bool>,
    search: Option<Search>,
}

impl Emulator {
    pub fn new(size: TermSize, palette: Palette) -> Self {
        Self::with_scrollback(size, palette, DEFAULT_SCROLLBACK)
    }

    /// A terminal that keeps `lines` of history (at most [`MAX_SCROLLBACK`]).
    pub fn with_scrollback(size: TermSize, palette: Palette, lines: usize) -> Self {
        let events = Listener::default();
        let config = Config {
            scrolling_history: lines.min(MAX_SCROLLBACK),
            ..Config::default()
        };
        let term = Term::new(config, &size, events.clone());
        Self {
            term,
            parser: Processor::new(),
            guard: Guard::default(),
            output: Vec::new(),
            parsed: 0,
            ready: 0,
            sync_until: None,
            events,
            palette,
            size,
            title: None,
            bell: false,
            force_full: true,
            last_selection: None,
            last_wraps: Vec::new(),
            search: None,
        }
    }

    // ---- Search ------------------------------------------------------------

    /// Start searching for `query` (case-insensitive, plain text), or stop
    /// with `None`. Every match is highlighted from the next frame on;
    /// `search_step` moves between them.
    pub fn search_set(&mut self, query: Option<&str>) {
        let query = query.map(str::trim).filter(|q| !q.is_empty());
        let had_focus = self.search.as_ref().is_some_and(|s| s.focused);
        self.search = query.and_then(|q| {
            let pattern = format!("(?i){}", regex::escape(q));
            Some(Search {
                grid: RegexSearch::new(&pattern).ok()?,
                row: regex::Regex::new(&pattern).ok()?,
                focused: false,
            })
        });
        if had_focus {
            // The old focus was shown as the selection; it no longer applies.
            self.term.selection = None;
        }
        self.force_full = true;
    }

    /// Move to the next match: up into history when `backward`, else down
    /// towards the newest output. Starts from the bottom of the viewport.
    /// The match becomes the selection and is scrolled into view.
    ///
    /// Walks the matches in the same order they are counted, so the focus
    /// is always one of the highlighted matches. (Searching backwards cell
    /// by cell can land on an overlapping match instead, such as the
    /// second "22" inside "222".)
    pub fn search_step(&mut self, backward: bool) -> Option<SearchHit> {
        let search = self.search.as_mut()?;
        // The focus is the selection, which the terminal keeps on the same
        // text as output scrolls it.
        let focus = if search.focused {
            self.term
                .selection
                .as_ref()
                .and_then(|s| s.to_range(&self.term))
                .map(|r| r.start)
        } else {
            None
        };
        let at = focus.unwrap_or_else(|| {
            let display_offset = self.term.grid().display_offset() as i32;
            if backward {
                let bottom = Line(self.term.screen_lines() as i32 - 1 - display_offset);
                Point::new(bottom, self.term.last_column())
            } else {
                Point::new(Line(-display_offset), Column(0))
            }
        });
        // Without a focus the match at `at` itself counts; with one, it is
        // the match being left.
        let include_at = focus.is_none();

        // One pass over every match, oldest first: the count, the next
        // match each way, and the ends to wrap round to.
        let start = Point::new(self.term.topmost_line(), Column(0));
        let end = Point::new(self.term.bottommost_line(), self.term.last_column());
        let mut total = 0u32;
        let mut first = None;
        let mut last = None;
        let mut next = None;
        for m in RegexIter::new(start, end, Direction::Right, &self.term, &mut search.grid) {
            total += 1;
            let s = *m.start();
            let hit = if backward {
                s < at || (include_at && s == at)
            } else {
                next.is_none() && (s > at || (include_at && s == at))
            };
            if hit {
                next = Some((total, m.clone()));
            }
            if first.is_none() {
                first = Some(m.clone());
            }
            last = Some(m);
        }
        let (index, found) = match next {
            Some(n) => n,
            None if backward => (total, last?),
            None => (1, first?),
        };
        search.focused = true;

        let mut selection = Selection::new(SelectionType::Simple, *found.start(), Side::Left);
        selection.update(*found.end(), Side::Right);
        self.term.selection = Some(selection);

        // Bring the match into view, centred when it was off screen.
        let display_offset = self.term.grid().display_offset() as i32;
        let screen = self.term.screen_lines() as i32;
        let line = found.start().line.0;
        let visible = line >= -display_offset && line < screen - display_offset;
        let mut offset = display_offset;
        if !visible {
            offset = (screen / 2 - line).clamp(0, self.term.history_size() as i32);
            self.term
                .scroll_display(Scroll::Delta(offset - display_offset));
        }
        self.force_full = true;

        Some(SearchHit {
            index,
            total,
            line: line + offset,
        })
    }

    // ---- Links -------------------------------------------------------------

    /// The link under a viewport cell: an OSC 8 hyperlink, or a URL, file
    /// path or IP address written in the text there. Either may run over
    /// several rows. Only a URL has `://` in it, which is how the UI tells
    /// what to do with one.
    pub fn link_at(&self, col: u16, line: i32) -> Option<Link> {
        let point = self.point_at(col, line);
        let grid = self.term.grid();
        if let Some(link) = grid[point].hyperlink() {
            // What it says on screen: the run of cells carrying this link.
            let same = |p: &Point| grid[*p].hyperlink().as_ref() == Some(&link);
            let run = |step: fn(&Self, Point) -> Option<Point>| {
                std::iter::successors(Some(point), move |p| step(self, *p).filter(same))
                    .take(MAX_WRAPPED)
            };
            let mut cells: Vec<Point> = run(Self::cell_before).collect();
            cells.reverse();
            cells.extend(run(Self::cell_after).skip(1));
            let shown: String = cells
                .iter()
                .map(|p| &grid[*p])
                .filter(|cell| !cell.flags.intersects(SPACERS))
                .map(|cell| cell.c)
                .collect();
            return Some(Link {
                hidden: shown.trim() != link.uri() || self.obscured(&cells),
                uri: link.uri().to_string(),
            });
        }
        let (first, last) = self.wrapped_rows(point.line);
        let (text, cells) = wrapped_text(grid, first, last);
        for found in crate::links::find(&text) {
            let cells = &cells[found.start..found.end];
            let end = *cells.last().expect("links are not empty");
            let end = match self.cell_after(end) {
                Some(spacer) if grid[end].flags.contains(Flags::WIDE_CHAR) => spacer,
                _ => end,
            };
            if point >= cells[0] && point <= end {
                return Some(Link {
                    uri: text[found.start..found.end].to_string(),
                    hidden: self.obscured(cells),
                });
            }
        }
        None
    }

    /// The cell before this one in its line of text, which may start rows
    /// further up.
    fn cell_before(&self, at: Point) -> Option<Point> {
        if at.column.0 > 0 {
            Some(Point::new(at.line, at.column - 1))
        } else {
            (at.line > self.term.topmost_line() && self.wraps(at.line - 1))
                .then(|| Point::new(at.line - 1, self.term.last_column()))
        }
    }

    /// The cell after this one in its line of text.
    fn cell_after(&self, at: Point) -> Option<Point> {
        if at.column < self.term.last_column() {
            Some(Point::new(at.line, at.column + 1))
        } else {
            (at.line < self.term.bottommost_line() && self.wraps(at.line))
                .then(|| Point::new(at.line + 1, Column(0)))
        }
    }

    /// Whether the text of a row goes on in the next because it was too
    /// long for one.
    fn wraps(&self, line: Line) -> bool {
        self.term.grid()[line][self.term.last_column()]
            .flags
            .contains(Flags::WRAPLINE)
    }

    /// The first and last of the rows that are one line of text with
    /// `line`, no further away than a link could reach.
    fn wrapped_rows(&self, line: Line) -> (Line, Line) {
        let reach = (MAX_WRAPPED / self.term.columns().max(1)) as i32 + 1;
        let (mut first, mut last) = (line, line);
        while first > self.term.topmost_line() && line - first < reach && self.wraps(first - 1) {
            first -= 1;
        }
        while last < self.term.bottommost_line() && last - line < reach && self.wraps(last) {
            last += 1;
        }
        (first, last)
    }

    /// The flags of the links in `lines` of the viewport, cell by cell for
    /// the whole viewport. `lines` are in order.
    fn link_marks(&self, lines: &[usize], display_offset: usize) -> Vec<u16> {
        let grid = self.term.grid();
        let cols = grid.columns();
        let mut marks = vec![0u16; cols * grid.screen_lines()];
        let mut done = None;
        for &l in lines {
            let line = Line(l as i32 - display_offset as i32);
            if done.is_some_and(|done| line <= done) {
                continue;
            }
            let (first, last) = self.wrapped_rows(line);
            done = Some(last);
            let (text, cells) = wrapped_text(grid, first, last);
            for found in crate::links::find(&text) {
                let flag = match found.kind {
                    crate::links::LinkKind::Url => frame::flags::LINK,
                    _ => frame::flags::PATH_OR_ADDRESS,
                };
                for p in &cells[found.start..found.end] {
                    let Ok(row) = usize::try_from(p.line.0 + display_offset as i32) else {
                        continue;
                    };
                    let at = row * cols + p.column.0;
                    let wide = grid[*p].flags.contains(Flags::WIDE_CHAR);
                    let end = (at + if wide { 2 } else { 1 }).min(marks.len());
                    if let Some(cells) = marks.get_mut(at..end) {
                        cells.iter_mut().for_each(|m| *m |= flag);
                    }
                }
            }
        }
        marks
    }

    /// The colours a cell is drawn in: its text, then its background.
    fn cell_colors(&self, cell: &Cell, overrides: &Colors) -> (Rgb, Rgb) {
        let cf = cell.flags;
        let mut f = self.palette.resolve(cell.fg, overrides, cf, true);
        let mut b = self.palette.resolve(cell.bg, overrides, cf, false);
        if cf.contains(Flags::DIM) {
            f = dim(f);
        }
        if cf.contains(Flags::INVERSE) {
            std::mem::swap(&mut f, &mut b);
        }
        if cf.contains(Flags::HIDDEN) {
            f = b;
        }
        (f, b)
    }

    /// Whether any character in `cells` can't be read: drawn in its
    /// background colour, or close to it, as concealed text is. Part of a
    /// link the user can't see could change where it goes, so such a link
    /// asks before it opens.
    fn obscured(&self, cells: &[Point]) -> bool {
        let overrides = self.term.colors();
        let near = |a: Rgb, b: Rgb| {
            (0..3).all(|i| ((a >> (8 * i)) & 0xFF).abs_diff((b >> (8 * i)) & 0xFF) < 32)
        };
        cells.iter().any(|p| {
            let cell = &self.term.grid()[*p];
            let (f, b) = self.cell_colors(cell, overrides);
            cell.c != ' ' && near(f, b)
        })
    }

    /// A viewport position as a grid point, clamped to cells that exist.
    /// `line` 0 is the top of the viewport; it may be negative or past the
    /// bottom while the pointer is dragged outside the terminal.
    fn point_at(&self, col: u16, line: i32) -> Point {
        let grid = self.term.grid();
        let line = Line(line - grid.display_offset() as i32)
            .clamp(self.term.topmost_line(), self.term.bottommost_line());
        let col = Column((col as usize).min(self.term.columns().saturating_sub(1)));
        Point::new(line, col)
    }

    /// Start a selection at a viewport cell. `side_right` is true when the
    /// pointer is in the right half of the cell.
    pub fn select_begin(&mut self, col: u16, line: i32, side_right: bool, kind: SelectKind) {
        let point = self.point_at(col, line);
        let ty = match kind {
            SelectKind::Simple => SelectionType::Simple,
            SelectKind::Word => SelectionType::Semantic,
            SelectKind::Line => SelectionType::Lines,
            SelectKind::Block => SelectionType::Block,
        };
        self.term.selection = Some(Selection::new(ty, point, side(side_right)));
        self.unfocus();
    }

    /// Move the free end of the selection.
    pub fn select_update(&mut self, col: u16, line: i32, side_right: bool) {
        let point = self.point_at(col, line);
        if let Some(sel) = self.term.selection.as_mut() {
            sel.update(point, side(side_right));
        }
    }

    pub fn select_clear(&mut self) {
        self.term.selection = None;
        self.unfocus();
    }

    /// The selection is no longer the search match: the person made or
    /// dropped one themselves.
    fn unfocus(&mut self) {
        if let Some(search) = self.search.as_mut() {
            if search.focused {
                search.focused = false;
                self.force_full = true;
            }
        }
    }

    /// The selected text, with trailing blanks trimmed and lines joined by
    /// newlines, or `None` when nothing is selected.
    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_to_string()
    }

    pub fn size(&self) -> TermSize {
        self.size
    }

    pub fn palette(&self) -> &Palette {
        &self.palette
    }

    pub fn set_palette(&mut self, palette: Palette) {
        self.palette = palette;
        self.force_full = true;
    }

    /// Make the next frame complete, whatever changed.
    pub fn invalidate(&mut self) {
        self.force_full = true;
    }

    /// Take bytes from the program and work through them, however long that
    /// takes. Returns what the program asked for.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<EmulatorEvent> {
        self.push(bytes);
        self.work(Duration::MAX).events
    }

    /// Take bytes from the program, for [`Emulator::work`] to go through.
    pub fn push(&mut self, bytes: &[u8]) {
        // A synchronized update that ran out of time ends before more
        // output lands, or that would be held back with it.
        self.end_stalled_sync(Instant::now());
        self.guard.filter(bytes, self.size, &mut self.output);
    }

    /// Work through the output taken so far for about `time`. A program can
    /// ask for a lot of work in a few bytes, so whoever shares the emulator
    /// should let others have it before going on with what is left.
    pub fn work(&mut self, time: Duration) -> Progress {
        let started = Instant::now();
        while self.find_ready() {
            let end = self.ready.min(self.parsed + STEP);
            self.parser
                .advance(&mut self.term, &self.output[self.parsed..end]);
            self.parsed = end;
            if started.elapsed() >= time {
                break;
            }
        }
        let more = self.find_ready();
        if self.parsed == self.output.len() {
            self.output.clear();
            (self.parsed, self.ready) = (0, 0);
        } else if self.parsed > 64 * 1024 {
            self.output.drain(..self.parsed);
            self.ready -= self.parsed;
            self.parsed = 0;
        }
        Progress {
            events: self.drain_events(),
            more,
        }
    }

    /// Whether there is output to parse now, having looked how far it may
    /// go. Full-screen programs wrap a redraw in a synchronized update (DEC
    /// mode 2026) so it lands in one go; until it ends, its output waits.
    fn find_ready(&mut self) -> bool {
        while self.parsed == self.ready {
            let waiting = &self.output[self.ready..];
            if waiting.is_empty() {
                return false;
            }
            if self.sync_until.is_some() {
                if let Some(at) = memmem::find(waiting, SYNC_END) {
                    self.ready += at + SYNC_END.len();
                } else if waiting.len() > SYNC_MAX {
                    self.ready = self.output.len();
                } else {
                    return false;
                }
                self.sync_until = None;
            } else if waiting.starts_with(SYNC_START) {
                self.ready += SYNC_START.len();
                self.parsed = self.ready;
                self.sync_until = Some(Instant::now() + SYNC_TIMEOUT);
            } else if let Some(at) = memmem::find(waiting, SYNC_START) {
                self.ready += at;
            } else {
                // The start of one may be split between two reads.
                let split = (1..SYNC_START.len())
                    .rev()
                    .find(|n| waiting.ends_with(&SYNC_START[..*n]))
                    .unwrap_or(0);
                self.ready = self.output.len() - split;
                if self.parsed == self.ready {
                    return false;
                }
            }
        }
        true
    }

    /// When the synchronized update in progress is given up on, or `None`
    /// when there is none.
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.sync_until
    }

    /// Let go of what a synchronized update holds back if it is past its
    /// deadline (the program never said it was done), so the screen does
    /// not stay frozen. [`Emulator::work`] then shows it. Says whether it
    /// was due.
    pub fn end_stalled_sync(&mut self, now: Instant) -> bool {
        self.sync_until.is_some_and(|d| d <= now) && self.end_sync()
    }

    /// Let go of what a synchronized update holds back, due or not, for
    /// when the program has ended and will never finish it. False when no
    /// update was in progress.
    pub fn end_sync(&mut self) -> bool {
        self.sync_until.take().is_some_and(|_| {
            self.ready = self.output.len();
            true
        })
    }

    /// Whether output is left that [`Emulator::work`] could go on with now.
    pub fn has_work(&mut self) -> bool {
        self.find_ready()
    }

    /// Put back the modes a program may have switched on, keeping the
    /// screen and scrollback, for when a new program takes over the session
    /// (a reconnect). Otherwise a full-screen program that was running when
    /// the connection dropped leaves its alternate screen up, which never
    /// rewraps on resize, and keeps mouse clicks going to the new shell
    /// instead of selecting text.
    pub fn reset_modes(&mut self) {
        // Whatever the old program left held back is shown, unless that
        // takes too long, and what it asked for is dropped: replies are not
        // for the new program.
        self.end_sync();
        let _ = self.work(Duration::from_millis(50));
        self.output.clear();
        (self.parsed, self.ready, self.sync_until) = (0, 0, None);
        self.guard = Guard::default();
        let mut reset: Vec<u8> = Vec::new();
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            // Back to the primary screen and the cursor saved with it.
            reset.extend_from_slice(b"\x1b[?1049l");
        }
        reset.extend_from_slice(
            concat!(
                // No mouse reports of any kind, focus reports or bracketed paste.
                "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l",
                // The wheel sends arrows on the alternate screen, as it
                // does from the start.
                "\x1b[?1007h",
                "\x1b[?1004l\x1b[?2004l",
                // Normal cursor and keypad keys, insert mode off, a line feed
                // that only moves down, wrapping on, a visible cursor of the
                // default shape.
                "\x1b[?1l\x1b>\x1b[4l\x1b[20l\x1b[?7h\x1b[?25h\x1b[0 q",
                // Plain text in the ordinary character set.
                "\x1b[0m\x1b(B\x0f",
                // The whole screen scrolls again and positions count from its
                // corner, not a margin; the cursor stays where it was.
                "\x1b7\x1b[?6l\x1b[r\x1b8",
            )
            .as_bytes(),
        );
        self.parser.advance(&mut self.term, &reset);
        let _ = self.drain_events();
        self.force_full = true;
    }

    pub fn resize(&mut self, size: TermSize) {
        if size == self.size {
            return;
        }
        self.size = size;
        self.term.resize(size);
        self.force_full = true;
    }

    /// Scroll the viewport: positive is up into history, negative back down.
    pub fn scroll(&mut self, delta: i32) {
        self.term.scroll_display(Scroll::Delta(delta));
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    pub fn scroll_page(&mut self, up: bool) {
        self.term
            .scroll_display(if up { Scroll::PageUp } else { Scroll::PageDown });
    }

    /// True when arrow keys should send SS3 sequences.
    pub fn app_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    /// The bytes that report a mouse event to the program, or `None` when
    /// it has not asked for mouse events of that kind.
    pub fn mouse_report(&self, event: crate::MouseEvent) -> Option<Vec<u8>> {
        crate::mouse::encode(*self.term.mode(), event)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// Build the next frame: every row if something invalidated the whole
    /// screen, otherwise only the rows that changed since the last call.
    pub fn frame(&mut self) -> Frame {
        let display_offset = self.term.grid().display_offset();
        let screen_lines = self.term.screen_lines();

        let full = self.force_full || matches!(self.term.damage(), TermDamage::Full);
        let mut lines: Vec<usize> = if full {
            (0..screen_lines).collect()
        } else {
            let mut lines: Vec<usize> = match self.term.damage() {
                TermDamage::Full => (0..screen_lines).collect(),
                TermDamage::Partial(iter) => iter.map(|b| b.line).collect(),
            };
            lines.sort_unstable();
            lines.dedup();
            lines
        };
        self.term.reset_damage();
        self.force_full = false;

        let (cursor, mode, selection) = {
            let content = self.term.renderable_content();
            let cursor = CursorState {
                line: content.cursor.point.line.0 + display_offset as i32,
                col: content.cursor.point.column.0 as u16,
                shape: match content.cursor.shape {
                    ansi::CursorShape::Block => CursorShape::Block,
                    ansi::CursorShape::Underline => CursorShape::Underline,
                    ansi::CursorShape::Beam => CursorShape::Beam,
                    ansi::CursorShape::HollowBlock => CursorShape::HollowBlock,
                    ansi::CursorShape::Hidden => CursorShape::Hidden,
                },
            };
            (cursor, content.mode, content.selection)
        };

        // Rows the selection covered or now covers must be repainted too.
        if selection != self.last_selection {
            if !full {
                for range in [self.last_selection, selection].into_iter().flatten() {
                    let first = range.start.line.0 + display_offset as i32;
                    let last = range.end.line.0 + display_offset as i32;
                    for l in first.max(0)..=last.min(screen_lines as i32 - 1) {
                        lines.push(l as usize);
                    }
                }
                lines.sort_unstable();
                lines.dedup();
            }
            self.last_selection = selection;
        }

        // A link may go on over the end of a row, so rows that are one line
        // of text with a changed one, or were, are painted again with it.
        let wraps: Vec<bool> = (0..screen_lines)
            .map(|l| self.wraps(Line(l as i32 - display_offset as i32)))
            .collect();
        let mut paint = vec![false; screen_lines];
        for l in lines.into_iter().filter(|l| *l < screen_lines) {
            paint[l] = true;
        }
        if !full {
            let joined =
                |l: usize| wraps[l] || self.last_wraps.get(l).is_some_and(|wrapped| *wrapped);
            for l in 1..screen_lines {
                paint[l] |= paint[l - 1] && joined(l - 1);
            }
            for l in (1..screen_lines).rev() {
                paint[l - 1] |= paint[l] && joined(l - 1);
            }
        }
        self.last_wraps = wraps;
        let lines: Vec<usize> = (0..screen_lines).filter(|l| paint[*l]).collect();

        let links = self.link_marks(&lines, display_offset);
        let cols = self.term.columns();
        let rows_changed = lines
            .into_iter()
            .map(|l| {
                let links = &links[l * cols..(l + 1) * cols];
                self.row_update(l, display_offset, selection.as_ref(), links)
            })
            .collect();

        let bell = std::mem::take(&mut self.bell);
        Frame {
            cols: self.size.cols,
            rows: self.size.rows,
            full,
            rows_changed,
            cursor,
            display_offset: display_offset as u32,
            history_len: self.term.history_size() as u32,
            default_fg: self.palette.foreground,
            default_bg: self.palette.background,
            cursor_color: self.palette.cursor,
            title: self.title.clone(),
            bell,
            app_cursor: mode.contains(TermMode::APP_CURSOR),
            alt_screen: mode.contains(TermMode::ALT_SCREEN),
            bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
            mouse_reporting: mode.intersects(TermMode::MOUSE_MODE),
            alternate_scroll: mode.contains(TermMode::ALTERNATE_SCROLL),
        }
    }

    fn row_update(
        &self,
        viewport_line: usize,
        display_offset: usize,
        selection: Option<&alacritty_terminal::selection::SelectionRange>,
        links: &[u16],
    ) -> RowUpdate {
        let grid = self.term.grid();
        let overrides = self.term.colors();
        let line = Line(viewport_line as i32 - display_offset as i32);
        let row = &grid[line];
        let cols = grid.columns();

        let mut glyphs = Vec::with_capacity(cols);
        let mut fg = Vec::with_capacity(cols);
        let mut bg = Vec::with_capacity(cols);
        let mut flags_out = Vec::with_capacity(cols);
        let mut underline = Vec::with_capacity(cols);

        let mut marks = links.to_vec();
        let focused_sel = selection.filter(|_| self.search.as_ref().is_some_and(|s| s.focused));
        if let Some(search) = &self.search {
            let (text, columns, wide) = row_text(grid, line);
            for m in search.row.find_iter(&text) {
                mark(
                    &mut marks,
                    &columns,
                    &wide,
                    m.start(),
                    m.end(),
                    frame::flags::MATCH,
                );
            }
        }

        for col in 0..cols {
            let cell = &row[Column(col)];
            let cf = cell.flags;

            let mut text = String::new();
            if cf.contains(Flags::WIDE_CHAR_SPACER) || cf.contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                // Drawn as part of the wide character before it.
            } else if cell.c != ' ' || cell.zerowidth().is_some() {
                text.push(cell.c);
                if let Some(zw) = cell.zerowidth() {
                    text.extend(zw.iter().take(MAX_MARKS));
                }
            }

            let (mut f, mut b) = self.cell_colors(cell, overrides);
            let u = match cell.underline_color() {
                _ if cf.contains(Flags::HIDDEN) => b,
                Some(c) => self.palette.resolve(c, overrides, cf, false),
                None => f,
            };

            let mut out = 0u16;
            if cf.contains(Flags::BOLD) {
                out |= frame::flags::BOLD;
            }
            if cf.contains(Flags::ITALIC) {
                out |= frame::flags::ITALIC;
            }
            if cf.contains(Flags::UNDERLINE) {
                out |= frame::flags::UNDERLINE;
            }
            if cf.contains(Flags::DOUBLE_UNDERLINE) {
                out |= frame::flags::DOUBLE_UNDERLINE;
            }
            if cf.contains(Flags::UNDERCURL) {
                out |= frame::flags::UNDERCURL;
            }
            if cf.contains(Flags::DOTTED_UNDERLINE) {
                out |= frame::flags::DOTTED_UNDERLINE;
            }
            if cf.contains(Flags::DASHED_UNDERLINE) {
                out |= frame::flags::DASHED_UNDERLINE;
            }
            if cf.contains(Flags::STRIKEOUT) {
                out |= frame::flags::STRIKEOUT;
            }
            if cf.contains(Flags::DIM) {
                out |= frame::flags::DIM;
            }
            if cf.contains(Flags::WIDE_CHAR) {
                out |= frame::flags::WIDE;
            }
            if cf.contains(Flags::WIDE_CHAR_SPACER) || cf.contains(Flags::LEADING_WIDE_CHAR_SPACER)
            {
                out |= frame::flags::WIDE_SPACER;
            }
            out |= marks[col];
            if cell.hyperlink().is_some() {
                out |= frame::flags::LINK;
            }
            // The match the search bar is on is solid yellow; the others
            // are a softer yellow so it stands out among them. It is the
            // selection, but only where the text still matches: output can
            // overwrite it.
            let point = Point::new(line, Column(col));
            let focused = out & frame::flags::MATCH != 0
                && focused_sel.is_some_and(|sel| sel.contains(point));
            if focused {
                b = self.palette.ansi[3];
                f = self.palette.background;
            } else if out & frame::flags::MATCH != 0 {
                b = mix(self.palette.ansi[3], self.palette.background, 0.45);
                f = self.palette.foreground;
            }
            if let Some(sel) = selection {
                if sel.contains(point) {
                    out |= frame::flags::SELECTED;
                    // The focused match is also the selection (so Copy
                    // works); it keeps its highlight.
                    if !focused {
                        b = self.palette.selection;
                        if out & frame::flags::MATCH != 0 {
                            f = self.palette.foreground;
                        }
                    }
                }
            }

            glyphs.push(text);
            fg.push(f);
            bg.push(b);
            flags_out.push(out);
            underline.push(u);
        }

        RowUpdate {
            line: viewport_line as u16,
            glyphs,
            fg,
            bg,
            flags: flags_out,
            underline,
        }
    }

    fn drain_events(&mut self) -> Vec<EmulatorEvent> {
        let events: Vec<Event> = std::mem::take(&mut *self.events.0.lock().unwrap());
        let mut out = Vec::new();
        let mut pty = Vec::new();
        for event in events {
            match event {
                Event::PtyWrite(s) => pty.extend_from_slice(s.as_bytes()),
                Event::Title(t) => {
                    let t = clean_title(&t);
                    self.title = Some(t.clone());
                    out.push(EmulatorEvent::Title(Some(t)));
                }
                Event::ResetTitle => {
                    self.title = None;
                    out.push(EmulatorEvent::Title(None));
                }
                Event::Bell => {
                    self.bell = true;
                    out.push(EmulatorEvent::Bell);
                }
                Event::ClipboardStore(_, text) => out.push(EmulatorEvent::ClipboardStore(text)),
                Event::ClipboardLoad(_, _) => {
                    // Reading the clipboard from a program is a security decision; off.
                }
                Event::ColorRequest(index, format) => {
                    let color = match index {
                        0..=255 => self.palette.indexed(index as u8),
                        256 => self.palette.foreground,
                        257 => self.palette.background,
                        258 => self.palette.cursor,
                        _ => self.palette.foreground,
                    };
                    let color = self.term.colors()[index].map(pack).unwrap_or(color);
                    pty.extend_from_slice(format(unpack(color)).as_bytes());
                }
                Event::TextAreaSizeRequest(format) => {
                    let size = WindowSize {
                        num_lines: self.size.rows,
                        num_cols: self.size.cols,
                        cell_width: 0,
                        cell_height: 0,
                    };
                    pty.extend_from_slice(format(size).as_bytes());
                }
                Event::Exit => out.push(EmulatorEvent::Exit),
                Event::ChildExit(_)
                | Event::Wakeup
                | Event::MouseCursorDirty
                | Event::CursorBlinkingChange => {}
            }
        }
        if !pty.is_empty() {
            out.insert(0, EmulatorEvent::PtyWrite(pty));
        }
        out
    }

    /// Plain text of the visible screen, for tests and thumbnails.
    pub fn screen_text(&self) -> String {
        let grid = self.term.grid();
        let display_offset = grid.display_offset();
        let mut s = String::new();
        for l in 0..grid.screen_lines() {
            let row = &grid[Line(l as i32 - display_offset as i32)];
            let mut line = String::new();
            for c in 0..grid.columns() {
                let cell = &row[Column(c)];
                if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    line.push(cell.c);
                }
            }
            s.push_str(line.trim_end());
            s.push('\n');
        }
        s
    }
}

/// Cells that hold no character of their own, beside a double-width one or
/// at the end of a row it did not fit in.
const SPACERS: Flags = Flags::WIDE_CHAR_SPACER.union(Flags::LEADING_WIDE_CHAR_SPACER);

/// About how many characters of a wrapped line are read on each side of a
/// row for a link that runs over it. Longer addresses are cut, and nothing
/// a server sends can make this read all of the history.
const MAX_WRAPPED: usize = 8 * 1024;

/// The rows from `first` to `last` as one text, with the cell each byte of
/// it came from.
fn wrapped_text(grid: &Grid<Cell>, first: Line, last: Line) -> (String, Vec<Point>) {
    let mut text = String::with_capacity(grid.columns());
    let mut cells = Vec::with_capacity(grid.columns());
    for line in first.0..=last.0 {
        let row = &grid[Line(line)];
        for col in (0..grid.columns()).map(Column) {
            let cell = &row[col];
            if cell.flags.intersects(SPACERS) {
                continue;
            }
            text.push(cell.c);
            cells.extend(std::iter::repeat_n(
                Point::new(Line(line), col),
                cell.c.len_utf8(),
            ));
        }
    }
    (text, cells)
}

/// A grid row as text, with the column each byte of it came from and which
/// columns hold a double-width character.
fn row_text(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    line: Line,
) -> (String, Vec<usize>, Vec<bool>) {
    let row = &grid[line];
    let mut text = String::with_capacity(grid.columns());
    let mut columns = Vec::with_capacity(grid.columns());
    let mut wide = vec![false; grid.columns()];
    for col in 0..grid.columns() {
        let cell = &row[Column(col)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER)
            || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        wide[col] = cell.flags.contains(Flags::WIDE_CHAR);
        let before = text.len();
        text.push(cell.c);
        columns.extend(std::iter::repeat_n(col, text.len() - before));
    }
    (text, columns, wide)
}

/// Set `flag` on the columns that bytes `start..end` of the row text came
/// from, including the spacer after a wide character.
fn mark(marks: &mut [u16], columns: &[usize], wide: &[bool], start: usize, end: usize, flag: u16) {
    for &col in columns.iter().take(end.min(columns.len())).skip(start) {
        marks[col] |= flag;
        if wide[col] && col + 1 < marks.len() {
            marks[col + 1] |= flag;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emu() -> Emulator {
        Emulator::new(TermSize::new(20, 4), Palette::promptly_dark())
    }

    #[test]
    fn search_highlights_steps_and_counts() {
        let mut e = emu();
        for i in 0..8 {
            e.feed(format!("line {i} needle\r\n").as_bytes());
        }
        e.feed(b"last NEEDLE here");
        let _ = e.frame();

        e.search_set(Some("needle"));
        let f = e.frame();
        assert!(f.full);
        let last = f.rows_changed.iter().find(|r| r.line == 3).unwrap();
        assert_ne!(
            last.flags[5] & frame::flags::MATCH,
            0,
            "matches ignore case"
        );
        assert_eq!(last.flags[4] & frame::flags::MATCH, 0);
        let p = Palette::promptly_dark();
        assert_eq!(last.bg[5], mix(p.ansi[3], p.background, 0.45));

        // Up from the bottom: the newest match first, then older ones,
        // scrolling into history when needed.
        let hit = e.search_step(true).unwrap();
        assert_eq!((hit.index, hit.total), (9, 9));
        assert_eq!(hit.line, 3);
        assert_eq!(e.selection_text().as_deref(), Some("NEEDLE"));
        let hit = e.search_step(true).unwrap();
        assert_eq!((hit.index, hit.total), (8, 9));
        for _ in 0..6 {
            e.search_step(true).unwrap();
        }
        let hit = e.search_step(true).unwrap();
        assert_eq!(hit.index, 1, "the oldest match");
        assert!(e.frame().display_offset > 0, "scrolled back to show it");
        // Past the first match wraps to the last.
        assert_eq!(e.search_step(true).unwrap().index, 9);
        // And forwards goes the other way.
        assert_eq!(e.search_step(false).unwrap().index, 1);

        e.search_set(None);
        let f = e.frame();
        assert!(f.full);
        assert!(
            e.selection_text().is_none(),
            "clearing the search drops its selection"
        );
        assert!(f
            .rows_changed
            .iter()
            .all(|r| r.flags.iter().all(|f| f & frame::flags::MATCH == 0)));
        assert!(e.search_step(true).is_none());
    }

    #[test]
    fn focused_match_is_one_of_the_counted_matches_and_stands_out() {
        // Typing "22" with "10.99.1.222" on screen: stepping back from the
        // bottom used to land on the overlapping second "22", which the
        // counter did not know ("0 of 1") and which was drawn half as a
        // match, half as a selection.
        let mut e = Emulator::new(TermSize::new(30, 3), Palette::promptly_dark());
        let p = Palette::promptly_dark();
        e.feed(b"addr 10.99.1.222");
        let _ = e.frame();

        e.search_set(Some("22"));
        let hit = e.search_step(true).unwrap();
        assert_eq!((hit.index, hit.total), (1, 1));
        assert_eq!(e.selection_text().as_deref(), Some("22"));
        let f = e.frame();
        let row = f.rows_changed.iter().find(|r| r.line == 0).unwrap();
        // "addr 10.99.1." is 13 columns; the match is columns 13 and 14.
        for col in [13, 14] {
            assert_eq!(row.bg[col], p.ansi[3], "column {col} is the focused match");
            assert_eq!(row.fg[col], p.background);
            assert_ne!(row.flags[col] & frame::flags::SELECTED, 0, "still copyable");
        }
        assert_eq!(row.flags[15] & frame::flags::MATCH, 0);
        assert_eq!(row.bg[15], p.background, "the last 2 is not part of it");

        // Typing one more character keeps the focus drawn as the focus, not
        // in the selection colour.
        e.search_set(Some("222"));
        let hit = e.search_step(true).unwrap();
        assert_eq!((hit.index, hit.total), (1, 1));
        let f = e.frame();
        let row = f.rows_changed.iter().find(|r| r.line == 0).unwrap();
        for bg in &row.bg[13..16] {
            assert_eq!(*bg, p.ansi[3]);
        }

        // Other matches are softer than the focused one.
        e.search_set(Some("9"));
        e.search_step(true).unwrap();
        let f = e.frame();
        let row = f.rows_changed.iter().find(|r| r.line == 0).unwrap();
        assert_eq!(row.bg[9], p.ansi[3], "the newest 9 is focused");
        assert_eq!(row.bg[8], mix(p.ansi[3], p.background, 0.45));
        assert_eq!(row.flags[8] & frame::flags::SELECTED, 0);
    }

    #[test]
    fn search_reaches_every_match_in_a_long_history() {
        let mut e = emu();
        for i in 0..6_000 {
            e.feed(format!("{i} x x\r\n").as_bytes());
        }
        e.feed(b"newest x");
        e.search_set(Some("x"));
        let hit = e.search_step(true).unwrap();
        assert_eq!((hit.index, hit.total), (12_001, 12_001), "the newest first");
        assert_eq!(hit.line, 3);
        assert_eq!(e.search_step(true).unwrap().index, 12_000);
        // Forwards past the newest wraps to the oldest still kept.
        e.search_step(false).unwrap();
        assert_eq!(e.search_step(false).unwrap().index, 1);
    }

    fn row(e: &mut Emulator, line: u16) -> RowUpdate {
        e.invalidate();
        e.frame()
            .rows_changed
            .into_iter()
            .find(|r| r.line == line)
            .unwrap()
    }

    #[test]
    fn the_focused_match_follows_output() {
        let p = Palette::promptly_dark();
        let mut e = emu();
        e.feed(b"a needle\r\nb");
        e.search_set(Some("needle"));
        assert_eq!(e.search_step(true).unwrap().line, 0);
        assert_eq!(row(&mut e, 0).bg[2], p.ansi[3]);

        // Output scrolls it up a row: the highlight moves with the text.
        e.feed(b"\r\nc\r\nd\r\ne");
        assert_eq!(
            row(&mut e, 0).bg[2],
            p.background,
            "c, d and e are not matches"
        );
        e.scroll(1);
        assert_eq!(row(&mut e, 0).bg[2], p.ansi[3]);
        e.scroll(-1);

        // Overwritten text is not drawn as a match any more.
        let mut e = emu();
        e.feed(b"a needle");
        e.search_set(Some("needle"));
        e.search_step(true).unwrap();
        e.feed(b"\rabcdefgh");
        let r = row(&mut e, 0);
        assert!(r.flags.iter().all(|f| f & frame::flags::MATCH == 0));
        assert_ne!(r.bg[2], p.ansi[3]);
    }

    #[test]
    fn selecting_by_hand_drops_the_search_focus() {
        let p = Palette::promptly_dark();
        let mut e = emu();
        e.feed(b"needle needle");
        e.search_set(Some("needle"));
        e.search_step(true).unwrap();
        assert_eq!(row(&mut e, 0).bg[7], p.ansi[3]);
        e.select_begin(0, 0, false, SelectKind::Simple);
        e.select_update(12, 0, true);
        let r = row(&mut e, 0);
        assert_eq!(
            r.bg[7], p.selection,
            "a selection made by hand looks like one"
        );
        e.select_clear();
        // Stepping again starts from the bottom of the screen.
        assert_eq!(e.search_step(true).unwrap().index, 2);
    }

    #[test]
    fn links_are_flagged_and_read_back() {
        let mut e = Emulator::new(TermSize::new(60, 4), Palette::promptly_dark());
        e.feed(b"see https://example.com/docs, now\r\n");
        e.feed(b"\x1b]8;;https://hidden.example/x\x1b\\click me\x1b]8;;\x1b\\ plain");
        let f = e.frame();
        let first = &f.rows_changed[0];
        assert_eq!(first.flags[3] & frame::flags::LINK, 0);
        assert_ne!(first.flags[4] & frame::flags::LINK, 0);
        assert_ne!(first.flags[27] & frame::flags::LINK, 0);
        assert_eq!(
            first.flags[28] & frame::flags::LINK,
            0,
            "the comma after the url is not part of it"
        );
        assert_eq!(
            e.link_at(10, 0),
            Some(Link {
                uri: "https://example.com/docs".into(),
                hidden: false
            }),
            "trailing punctuation is not part of the link"
        );
        assert_eq!(e.link_at(1, 0), None);

        let second = &f.rows_changed[1];
        assert_ne!(second.flags[0] & frame::flags::LINK, 0);
        assert_ne!(second.flags[7] & frame::flags::LINK, 0);
        assert_eq!(second.flags[9] & frame::flags::LINK, 0);
        assert_eq!(
            e.link_at(2, 1),
            Some(Link {
                uri: "https://hidden.example/x".into(),
                hidden: true
            }),
            "its text is not where it goes"
        );
        assert_eq!(e.link_at(12, 1), None);

        // A hyperlink that shows its own address hides nothing.
        e.feed(b"\r\n\x1b]8;;https://a.example/\x1b\\https://a.example/\x1b]8;;\x1b\\");
        assert_eq!(e.link_at(3, 2).map(|l| l.hidden), Some(false));
    }

    /// The viewport rows and columns of `f` that are drawn as links.
    fn link_cells(f: &Frame) -> Vec<(u16, usize)> {
        let mut out = Vec::new();
        for r in &f.rows_changed {
            for (col, flags) in r.flags.iter().enumerate() {
                if flags & frame::flags::LINK != 0 {
                    out.push((r.line, col));
                }
            }
        }
        out
    }

    #[test]
    fn a_link_that_wraps_is_one_link() {
        let mut e = Emulator::new(TermSize::new(20, 5), Palette::promptly_dark());
        let url = "https://example.com/login?code=0123456789abcdef";
        e.feed(format!("go {url} now").as_bytes());
        let whole = Some(Link {
            uri: url.into(),
            hidden: false,
        });
        for (col, line) in [(3, 0), (19, 0), (0, 1), (19, 1), (0, 2), (9, 2)] {
            assert_eq!(e.link_at(col, line), whole, "at {col}, {line}");
        }
        assert_eq!(e.link_at(2, 0), None);
        assert_eq!(e.link_at(10, 2), None);
        let f = e.frame();
        let cells = link_cells(&f);
        assert_eq!(cells.len(), url.len());
        assert_eq!((cells[0], cells[url.len() - 1]), ((0, 3), (2, 9)));

        // Scrolled so that it starts above the window.
        e.feed(b"\r\n1\r\n2\r\n3\r\n4");
        assert_eq!(e.link_at(0, 0), whole);
        assert_eq!(link_cells(&e.frame()).len(), 10);
        // A line that ends at the edge by itself does not go on.
        let mut e = Emulator::new(TermSize::new(20, 5), Palette::promptly_dark());
        e.feed(b"https://a.example/01\r\n23");
        assert_eq!(e.link_at(5, 0).unwrap().uri, "https://a.example/01");
        assert_eq!(e.link_at(0, 1), None);
    }

    #[test]
    fn rows_of_a_wrapped_link_are_painted_together() {
        let mut e = Emulator::new(TermSize::new(20, 5), Palette::promptly_dark());
        e.feed(b"one\r\ngo to this one: http");
        assert!(link_cells(&e.frame()).is_empty());
        // The rest arrives on the next row and makes the first a link too.
        e.feed(b"s://a.example/");
        let f = e.frame();
        assert!(!f.full);
        let cells = link_cells(&f);
        assert!(
            cells.contains(&(1, 16)) && cells.contains(&(2, 0)),
            "{cells:?}"
        );
        assert!(f.rows_changed.iter().all(|r| r.line < 3), "and no more");
        // Its start is written over: the rest is no link any more.
        e.feed(b"\x1b[2;1Hsomething else here!");
        let f = e.frame();
        assert!(f.rows_changed.iter().any(|r| r.line == 2));
        assert!(link_cells(&f).is_empty());
    }

    #[test]
    fn a_hyperlink_that_wraps_and_shows_its_address_hides_nothing() {
        let mut e = Emulator::new(TermSize::new(20, 5), Palette::promptly_dark());
        let url = "https://example.com/a/long/way/down";
        e.feed(format!("see \x1b]8;;{url}\x1b\\{url}\x1b]8;;\x1b\\ ok").as_bytes());
        for (col, line) in [(4, 0), (19, 0), (0, 1), (18, 1)] {
            assert_eq!(
                e.link_at(col, line),
                Some(Link {
                    uri: url.into(),
                    hidden: false
                }),
                "at {col}, {line}"
            );
        }
        // With a part concealed on the second row, it asks from the first.
        e.feed(b"\x1b[2J\x1b[H\x1b]8;;https://trusted.example@evil.example/\x1b\\https://trusted.example\x1b[8m@evil.example/\x1b[28m\x1b]8;;\x1b\\");
        assert_eq!(e.link_at(3, 0).map(|l| l.hidden), Some(true));
        e.feed(b"\x1b[2J\x1b[Hhttps://trusted.example\x1b[8m@evil.example/\x1b[28m");
        assert_eq!(e.link_at(3, 0).map(|l| l.hidden), Some(true));
    }

    #[test]
    fn a_hyperlink_ends_where_the_program_ends_the_line() {
        // The same link on two rows, the first one full to its edge.
        let url = "https://example.com/";
        let mut e = Emulator::new(TermSize::new(url.len() as u16, 5), Palette::promptly_dark());
        let marked = format!("\x1b]8;id=1;{url}\x1b\\{url}\x1b]8;;\x1b\\");
        e.feed(format!("{marked}\r\n{marked}").as_bytes());
        for line in [0, 1] {
            assert_eq!(e.link_at(3, line).map(|l| l.hidden), Some(false));
        }
    }

    #[test]
    fn a_link_with_a_part_you_cannot_see_asks_first() {
        let mut e = Emulator::new(TermSize::new(80, 4), Palette::promptly_dark());
        // Its text matches its address, but the host part is concealed.
        e.feed(b"\x1b]8;;https://trusted.example@evil.example/\x1b\\https://trusted.example\x1b[8m@evil.example/\x1b[28m\x1b]8;;\x1b\\\r\n");
        assert_eq!(e.link_at(3, 0).map(|l| l.hidden), Some(true));
        // The same trick on a plain address the terminal spotted itself.
        e.feed(b"https://trusted.example\x1b[8m@evil.example/\x1b[28m\r\n");
        assert_eq!(e.link_at(3, 1).map(|l| l.hidden), Some(true));
        // Or drawn in the background colour instead of concealed.
        e.feed(b"https://trusted.example\x1b[30;40m@evil.example/\x1b[0m\r\n");
        assert_eq!(e.link_at(3, 2).map(|l| l.hidden), Some(true));
        // The same black written two different ways, as a plain address
        // and as a hyperlink whose text matches its address.
        e.feed(b"https://trusted.example\x1b[38;2;0;0;0;48;5;16m@evil.example/\x1b[0m");
        assert_eq!(e.link_at(3, 3).map(|l| l.hidden), Some(true));
        let mut e = Emulator::new(TermSize::new(80, 4), Palette::promptly_dark());
        e.feed(b"\x1b]8;;https://trusted.example@evil.example/\x1b\\https://trusted.example\x1b[38;2;0;0;0;48;5;16m@evil.example/\x1b[0m\x1b]8;;\x1b\\\r\n");
        assert_eq!(e.link_at(3, 0).map(|l| l.hidden), Some(true));
        // Nearly the background colour is as good as hidden.
        e.feed(b"https://trusted.example\x1b[38;2;8;8;8;48;2;0;0;0m@evil.example/\x1b[0m\r\n");
        assert_eq!(e.link_at(3, 1).map(|l| l.hidden), Some(true));
        // Ordinary coloured text is still just a link.
        e.feed(b"\x1b[32mhttps://trusted.example/\x1b[0m");
        assert_eq!(e.link_at(3, 2).map(|l| l.hidden), Some(false));
    }

    #[test]
    fn text_lands_in_the_grid() {
        let mut e = emu();
        e.feed(b"hello\r\nworld");
        assert_eq!(e.screen_text(), "hello\nworld\n\n\n");
        let f = e.frame();
        assert!(f.full, "the first frame is complete");
        assert_eq!(f.rows_changed.len(), 4);
        assert_eq!(f.rows_changed[0].glyphs[0], "h");
        assert_eq!(
            f.rows_changed[0].glyphs[5], "",
            "blank cells carry no glyph"
        );
        assert_eq!(f.cursor.line, 1);
        assert_eq!(f.cursor.col, 5);
    }

    #[test]
    fn partial_frames_only_carry_changed_rows() {
        let mut e = emu();
        e.feed(b"one\r\ntwo\r\nthree");
        let _ = e.frame();
        e.feed(b"\x1b[1;1Hxyz");
        let f = e.frame();
        assert!(!f.full);
        let lines: Vec<u16> = f.rows_changed.iter().map(|r| r.line).collect();
        assert!(lines.contains(&0), "edited row is reported: {lines:?}");
        assert!(
            lines.contains(&2),
            "the row the cursor left is reported: {lines:?}"
        );
        assert!(
            !lines.contains(&1),
            "untouched row is not reported: {lines:?}"
        );
    }

    #[test]
    fn colours_and_styles_resolve() {
        let mut e = emu();
        e.feed(b"\x1b[1;31mR\x1b[0m \x1b[7mI\x1b[0m \x1b[38;2;1;2;3mT");
        let f = e.frame();
        let r = &f.rows_changed[0];
        assert_eq!(r.fg[0], Palette::promptly_dark().ansi[1]);
        assert_ne!(r.flags[0] & frame::flags::BOLD, 0);
        assert_eq!(
            r.fg[2],
            Palette::promptly_dark().background,
            "inverse swaps"
        );
        assert_eq!(r.bg[2], Palette::promptly_dark().foreground);
        assert_eq!(r.fg[4], 0x010203, "truecolor passes through");
    }

    #[test]
    fn queries_are_answered_back_to_the_program() {
        let mut e = emu();
        let events = e.feed(b"\x1b[6n");
        assert!(matches!(&events[0], EmulatorEvent::PtyWrite(b) if b == b"\x1b[1;1R"));
    }

    #[test]
    fn title_and_bell_are_reported() {
        let mut e = emu();
        let events = e.feed(b"\x1b]0;hello\x07\x07");
        assert!(events.contains(&EmulatorEvent::Title(Some("hello".into()))));
        assert!(events.contains(&EmulatorEvent::Bell));
        let f = e.frame();
        assert_eq!(f.title.as_deref(), Some("hello"));
        assert!(f.bell);
        assert!(!e.frame().bell, "bell is reported once");
    }

    #[test]
    fn scrollback_and_resize() {
        let mut e = emu();
        for i in 0..10 {
            e.feed(format!("line {i}\r\n").as_bytes());
        }
        let f = e.frame();
        assert!(f.history_len > 0);
        e.scroll(3);
        let f = e.frame();
        assert_eq!(f.display_offset, 3);
        assert!(f.full, "scrolling repaints everything");
        e.resize(TermSize::new(30, 6));
        let f = e.frame();
        assert_eq!((f.cols, f.rows), (30, 6));
        assert_eq!(f.rows_changed.len(), 6);
    }

    #[test]
    fn alternate_screen_restores_the_primary_screen() {
        let mut e = emu();
        e.feed(b"primary");
        e.feed(b"\x1b[?1049h\x1b[2Jalt screen");
        assert!(e.frame().alt_screen);
        assert!(e.screen_text().contains("alt screen"));
        assert!(!e.screen_text().contains("primary"));
        e.feed(b"\x1b[?1049l");
        let f = e.frame();
        assert!(!f.alt_screen);
        assert!(f.full, "leaving the alternate screen repaints everything");
        assert!(e.screen_text().starts_with("primary"));
    }

    #[test]
    fn a_program_can_stop_the_wheel_sending_arrows() {
        let mut e = emu();
        assert!(e.frame().alternate_scroll, "on from the start");
        e.feed(b"\x1b[?1007l");
        assert!(!e.frame().alternate_scroll);
        e.reset_modes();
        assert!(e.frame().alternate_scroll, "back on for the next program");
    }

    #[test]
    fn reset_modes_drops_what_a_dropped_program_left_on() {
        let mut e = emu();
        e.feed(b"before the drop\r\n");
        // A full-screen program: alternate screen, mouse, bracketed paste,
        // application cursor keys, a scroll region and a hidden cursor.
        e.feed(b"\x1b[?1049h\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[?1h\x1b[?25l\x1b[2;5rtmux");
        let f = e.frame();
        assert!(f.alt_screen && f.mouse_reporting && f.bracketed_paste && f.app_cursor);

        e.reset_modes();
        let f = e.frame();
        assert!(f.full);
        assert!(!f.alt_screen, "back on the primary screen, which rewraps");
        assert!(!f.mouse_reporting, "clicks select again");
        assert!(!f.bracketed_paste);
        assert!(!f.app_cursor);
        assert!(
            e.screen_text().starts_with("before the drop"),
            "the screen is kept"
        );
        assert!(!e.screen_text().contains("tmux"));
        let mouse = crate::MouseEvent {
            action: crate::MouseAction::Press(crate::MouseButton::Left),
            col: 0,
            row: 0,
            shift: false,
            alt: false,
            ctrl: false,
        };
        assert_eq!(e.mouse_report(mouse), None);

        // The cursor stays put and the whole screen scrolls again.
        e.feed(b"after\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8\r\n9");
        assert!(e.screen_text().contains("9"));
        assert!(
            e.frame().history_len > 0,
            "lines scroll off the top into history"
        );
    }

    #[test]
    fn reset_modes_turns_off_origin_mode() {
        let mut e = emu();
        // The old program counted positions from a margin.
        e.feed(b"\x1b[2;3r\x1b[?6h");
        e.reset_modes();
        // A new program that sets a margin still addresses the whole screen.
        e.feed(b"\x1b[2;3r\x1b[1;1Htop");
        assert!(e.screen_text().starts_with("top"), "{}", e.screen_text());
    }

    #[test]
    fn reset_modes_leaves_the_primary_screen_alone() {
        let mut e = emu();
        e.feed(b"one\r\ntwo");
        e.reset_modes();
        e.feed(b" more");
        assert!(e.screen_text().starts_with("one\ntwo more"));
    }

    #[test]
    fn selection_marks_cells_and_reads_back_as_text() {
        let mut e = emu();
        e.feed(b"hello world\r\nsecond line");
        let _ = e.frame();
        e.select_begin(0, 0, false, SelectKind::Simple);
        e.select_update(4, 0, true);
        let f = e.frame();
        assert!(!f.full);
        // The selected row is resent (so is the cursor's row, which the
        // emulator always reports); untouched rows are not.
        let lines: Vec<u16> = f.rows_changed.iter().map(|r| r.line).collect();
        assert!(lines.contains(&0), "selected row is resent: {lines:?}");
        assert!(!lines.contains(&2), "untouched row is not: {lines:?}");
        let r = f.rows_changed.iter().find(|r| r.line == 0).unwrap();
        assert_ne!(r.flags[0] & frame::flags::SELECTED, 0);
        assert_eq!(r.bg[0], Palette::promptly_dark().selection);
        assert_eq!(r.flags[5] & frame::flags::SELECTED, 0);
        assert_eq!(e.selection_text().as_deref(), Some("hello"));

        // Extend onto the next line: both rows are resent.
        e.select_update(5, 1, true);
        let f = e.frame();
        let lines: Vec<u16> = f.rows_changed.iter().map(|r| r.line).collect();
        assert_eq!(lines, vec![0, 1]);
        assert_eq!(e.selection_text().as_deref(), Some("hello world\nsecond"));

        e.select_clear();
        let f = e.frame();
        let lines: Vec<u16> = f.rows_changed.iter().map(|r| r.line).collect();
        assert_eq!(lines, vec![0, 1], "rows the selection left are resent");
        assert_eq!(f.rows_changed[0].flags[0] & frame::flags::SELECTED, 0);
        assert!(e.selection_text().is_none());
    }

    #[test]
    fn word_and_line_selection_and_out_of_range_points() {
        let mut e = emu();
        e.feed(b"cd /srv/app && ls\r\nnext");
        e.select_begin(5, 0, false, SelectKind::Word);
        assert_eq!(e.selection_text().as_deref(), Some("/srv/app"));
        // Whole lines end with a newline, so pasting them runs them.
        e.select_begin(3, 0, false, SelectKind::Line);
        assert_eq!(e.selection_text().as_deref(), Some("cd /srv/app && ls\n"));
        // Dragging far outside the viewport clamps to the last row, so the
        // two blank rows under "next" come along.
        e.select_update(999, 99, true);
        assert_eq!(
            e.selection_text().as_deref(),
            Some("cd /srv/app && ls\nnext\n\n\n")
        );
    }

    #[test]
    fn wide_characters_take_two_cells() {
        let mut e = emu();
        e.feed("日本".as_bytes());
        let f = e.frame();
        let r = &f.rows_changed[0];
        assert_eq!(r.glyphs[0], "日");
        assert_ne!(r.flags[0] & frame::flags::WIDE, 0);
        assert_eq!(r.glyphs[1], "");
        assert_ne!(r.flags[1] & frame::flags::WIDE_SPACER, 0);
        assert_eq!(r.glyphs[2], "本");
    }

    #[test]
    fn paths_and_addresses_are_flagged_apart_from_links() {
        let mut e = Emulator::new(TermSize::new(60, 4), Palette::promptly_dark());
        e.feed(b"log /var/log/syslog via 10.0.0.1:22 v1.2.3");
        let f = e.frame();
        let r = &f.rows_changed[0];
        let path = frame::flags::PATH_OR_ADDRESS;
        assert_eq!(r.flags[3] & path, 0);
        assert_ne!(r.flags[4] & path, 0);
        assert_ne!(r.flags[18] & path, 0);
        assert_eq!(
            r.flags[4] & frame::flags::LINK,
            0,
            "paths are not drawn as links"
        );
        assert_ne!(r.flags[24] & path, 0);
        assert_ne!(r.flags[34] & path, 0);
        assert!(r.flags[36..].iter().all(|f| f & path == 0), "not a version");
        assert_eq!(
            e.link_at(10, 0).map(|l| l.uri).as_deref(),
            Some("/var/log/syslog")
        );
        assert_eq!(
            e.link_at(30, 0).map(|l| l.uri).as_deref(),
            Some("10.0.0.1:22")
        );
        assert_eq!(e.link_at(38, 0), None);
    }

    #[test]
    fn underline_styles_and_colours_reach_the_frame() {
        let p = Palette::promptly_dark();
        let mut e = Emulator::new(TermSize::new(20, 2), Palette::promptly_dark());
        // Plain, curly in red (58;2), dotted in palette blue (58;5;4),
        // dashed, double, and curly after the colour was reset (59).
        e.feed(b"\x1b[4mA\x1b[4:3;58;2;255;0;0mB\x1b[4:4;58;5;4mC\x1b[59;4:5mD\x1b[4:2mE\x1b[0m");
        e.feed(b"\x1b[31;4:3mF\x1b[0m");
        let f = e.frame();
        let r = &f.rows_changed[0];
        assert_ne!(r.flags[0] & frame::flags::UNDERLINE, 0);
        assert_ne!(r.flags[1] & frame::flags::UNDERCURL, 0);
        assert_ne!(r.flags[2] & frame::flags::DOTTED_UNDERLINE, 0);
        assert_ne!(r.flags[3] & frame::flags::DASHED_UNDERLINE, 0);
        assert_ne!(r.flags[4] & frame::flags::DOUBLE_UNDERLINE, 0);
        assert_eq!(
            r.flags[1] & frame::flags::UNDERLINE,
            0,
            "one style at a time"
        );
        assert_eq!(r.underline[0], p.foreground, "no colour set: the text's");
        assert_eq!(r.underline[1], 0xFF0000);
        assert_eq!(r.underline[2], p.ansi[4]);
        assert_eq!(r.underline[3], p.foreground, "59 resets it");
        assert_ne!(r.flags[5] & frame::flags::UNDERCURL, 0);
        assert_eq!(r.underline[5], p.ansi[1], "follows red text");
    }

    #[test]
    fn scrollback_keeps_the_lines_asked_for() {
        let mut e = Emulator::with_scrollback(TermSize::new(20, 4), Palette::promptly_dark(), 50);
        for i in 0..200 {
            e.feed(format!("{i}\r\n").as_bytes());
        }
        assert_eq!(e.frame().history_len, 50);
        // Asking for more than the most allowed gets the most allowed.
        let mut big =
            Emulator::with_scrollback(TermSize::new(2, 4), Palette::promptly_dark(), 1 << 30);
        big.feed(&b"x\r\n".repeat(MAX_SCROLLBACK + 100));
        assert_eq!(big.frame().history_len as usize, MAX_SCROLLBACK);
    }

    #[test]
    fn a_synchronized_update_that_never_ends_is_shown_after_a_while() {
        let mut e = emu();
        e.feed(b"before");
        let _ = e.frame();

        // Begun and ended: shown at once.
        e.feed(b"\x1b[?2026h\rfirst\x1b[?2026l");
        assert!(e.screen_text().starts_with("first"));
        assert!(e.sync_deadline().is_none());

        // Begun and never ended: held back until its deadline.
        e.feed(b"\x1b[?2026h\rsecond\x07");
        assert!(e.screen_text().starts_with("first"), "held back for now");
        let deadline = e.sync_deadline().expect("a deadline");
        assert!(deadline <= Instant::now() + std::time::Duration::from_millis(150));
        assert!(!e.end_stalled_sync(Instant::now()), "not due yet");
        assert!(e.end_stalled_sync(deadline), "due");
        let events = e.work(Duration::MAX).events;
        assert!(
            events.contains(&EmulatorEvent::Bell),
            "its bell still rings"
        );
        assert!(e.screen_text().starts_with("second"));
        assert!(e.sync_deadline().is_none());
        assert!(e.frame().rows_changed.iter().any(|r| r.glyphs[0] == "s"));

        // Output arriving after the deadline is not held back either.
        e.feed(b"\x1b[?2026h\rthird!");
        std::thread::sleep(std::time::Duration::from_millis(160));
        e.feed(b" more");
        assert!(e.screen_text().starts_with("third! more"));
    }

    #[test]
    fn synchronized_updates_are_found_wherever_reads_split_them() {
        let output = b"one\x1b[?2026h\rtwo\x1b[?2026l\x1b[?2026h\rsix\x1b[?2026lty";
        for size in 1..output.len() {
            let mut e = emu();
            for part in output.chunks(size) {
                e.feed(part);
                let screen = e.screen_text();
                let shown = screen.lines().next().unwrap().to_string();
                assert!(
                    ["", "o", "on", "one", "two", "six", "sixt", "sixty"].contains(&&*shown),
                    "{shown:?} in reads of {size}"
                );
            }
            assert!(e.screen_text().starts_with("sixty"), "reads of {size}");
            assert!(e.sync_deadline().is_none());
        }
        // One that holds back too much is let go.
        let mut e = emu();
        e.feed(b"\x1b[?2026h");
        e.feed(&vec![b'x'; SYNC_MAX + 1]);
        assert!(e.sync_deadline().is_none());
        assert!(e.screen_text().starts_with("xxx"));
    }

    #[test]
    fn work_stops_when_its_time_is_up_and_goes_on_later() {
        let mut e = emu();
        e.push(&b"line\r\n".repeat(1000));
        e.push(b"last\x07");
        let mut turns = 0;
        let mut events = Vec::new();
        loop {
            let progress = e.work(Duration::ZERO);
            events.extend(progress.events);
            turns += 1;
            if !progress.more {
                break;
            }
        }
        assert!(turns > 10, "{turns}");
        assert_eq!(events, [EmulatorEvent::Bell]);
        assert!(e.screen_text().trim_end().ends_with("last"));
        assert!(!e.work(Duration::ZERO).more);
    }

    #[test]
    fn a_few_bytes_cannot_ask_for_much_work_or_memory() {
        let size = TermSize::new(200, 60);
        // Each repeated for 16 KB. Without limits the first takes
        // seconds and the last hundreds of megabytes.
        for sequence in [
            "x\x1b[65535b",
            "\x1b[3g\x1b[200G\x1b[65535Z",
            "\x1b[3g\x1b[G\x1b[65535I",
            "\u{301}\x1b[65535b",
            "\x1b[22;0t",
        ] {
            let mut e = Emulator::new(size, Palette::promptly_dark());
            e.feed(format!("e\x1b]0;{}\x07", "t".repeat(60_000)).as_bytes());
            e.push(&sequence.as_bytes().repeat(16 * 1024 / sequence.len()));
            let mut longest = Duration::ZERO;
            loop {
                let started = Instant::now();
                let more = e.work(Duration::from_millis(8)).more;
                longest = longest.max(started.elapsed());
                if !more {
                    break;
                }
            }
            // Generous, for a slow machine and a build without optimising.
            assert!(
                longest < Duration::from_millis(250),
                "{sequence:?}: {longest:?}"
            );
            let frame = e.frame();
            assert!(frame.title.unwrap().len() <= 256);
            let widest = frame.rows_changed.iter().flat_map(|r| &r.glyphs);
            assert!(widest.map(|g| g.chars().count()).max().unwrap() <= 1 + MAX_MARKS);
        }
    }

    #[test]
    fn a_title_cannot_disguise_itself() {
        let mut e = emu();
        let events = e.feed("\x1b]0;prod\u{202e}bd\u{200b}\x07".as_bytes());
        assert_eq!(events, [EmulatorEvent::Title(Some("prodbd".into()))]);
        assert_eq!(e.frame().title.as_deref(), Some("prodbd"));
    }
}
