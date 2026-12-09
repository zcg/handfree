//! The context bar in the footer, and the slam it plays when the model shrinks its own context.
//!
//! At rest the bar sits in the footer, filled with the accent. When the model edits its context the bar moves up
//! to a stage between the activity line and the input, sliding to the left edge with its length unchanged (TRAVEL
//! frames). There "The model is editing its own context" shimmers behind a breathing diamond for a while (WAIT), the
//! slam plays, the result line holds (HOLD) and the bar slides back down; the result line then stays in the scrollback
//! exactly as it was on the stage.
//!
//! The slam follows a 30 fps keyframe plan (drawn at 60 fps, positions interpolated): the edge pulls back a little
//! (frames 16-30), slams back to the new level with a light trail (30-44), and on impact (44) the number turns white,
//! sparks fly above and below and the stage shakes by a column, before a damped wobble settles it. Glow and scaling,
//! which a terminal cannot draw, become brighter cells and round font-dot sparks; backgrounds stay untouched so the effect
//! works on any terminal colours.

use crate::style::{self, Palette};
use std::time::Instant;

pub const FPS: f64 = 30.0;
pub const ARM: f64 = 16.0;
pub const GO: f64 = 30.0;
pub const HIT: f64 = 44.0;
pub const END: f64 = 90.0; // keyframes, in frames of a 30 fps clock
pub const TRAVEL: f64 = 10.0; // frames to move between the footer and the stage, each way
pub const WAIT: f64 = 60.0;
pub const HOLD: f64 = 45.0; // frames on the stage before the slam starts and after it ends
pub const TOTAL: f64 = 2.0 * TRAVEL + WAIT + END + HOLD;
pub const BREATH: f64 = 2.6; // seconds: one pulse of the working dot
pub const SWEEP: f64 = 3.0; // seconds: the shortest light sweep
pub const PULSE: f64 = 1.2; // seconds: one breath of the diamond while the edit is under way
pub const REFRESH: f64 = 60.0; // redraws a second while a slam plays
pub const STAGE_ROWS: usize = 4; // sparks, the label, the bar, sparks

/// The widest bar or shimmer taken seriously. Both are as wide as the terminal, so anything larger is a
/// miscount — and a miscount used as a length asks the allocator for an impossible buffer.
const MAX_CELLS: usize = 4096;
pub const WHITE: &str = "#ffffff";

/// One cell of the bar or the stage, with the colours it is drawn in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub bold: bool,
}

impl Cell {
    pub fn new(ch: char) -> Cell {
        Cell {
            ch,
            fg: None,
            bg: None,
            bold: false,
        }
    }

    pub fn fg(ch: char, fg: &str) -> Cell {
        Cell {
            ch,
            fg: Some(fg.to_string()),
            bg: None,
            bold: false,
        }
    }
}

/// Colours for n letters with a band of light sweeping slowly along them: grey letters lit toward white on a dark
/// terminal, toward the text colour on a light one. No hue at all, so nothing in between can look muddy.
pub fn shimmer(n: usize, secs: f64, p: &Palette) -> Vec<String> {
    let n = n.min(MAX_CELLS);
    let dark = style::is_dark(p);
    let peak = if dark { WHITE } else { p.text };
    let period = SWEEP.max((n as f64 + 8.0) / 9.0); // about nine letters a second, at least SWEEP seconds a pass
    let centre = ((secs % period) / period) * (n as f64 + 8.0) - 4.0;
    (0..n)
        .map(|i| {
            let lit = (1.0 - (i as f64 - centre).abs() / 5.0).max(0.0).powf(1.2);
            style::blend(p.dim, peak, 0.9 * lit)
        })
        .collect()
}

pub fn ease(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    u * u * (3.0 - 2.0 * u)
}

/// The kinds of bar: a thin line; a longer thin line; a solid bar in 1/8 cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Line,
    Wide,
    Block,
}

impl Kind {
    pub fn parse(name: &str) -> Option<Kind> {
        match name {
            "line" => Some(Kind::Line),
            "wide" => Some(Kind::Wide),
            "block" => Some(Kind::Block),
            _ => None,
        }
    }
}

pub const KINDS: [&str; 3] = ["line", "wide", "block"];
const PARTS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];

/// How many cells the footer's bar gets in a footer this wide (0: no room for a bar).
pub fn bar_width(columns: usize, kind: Kind) -> usize {
    if columns < 72 {
        return 0;
    }
    if kind == Kind::Wide {
        if columns < 90 {
            16
        } else if columns < 100 {
            24
        } else if columns < 140 {
            40
        } else {
            48
        }
    } else if columns < 90 {
        12
    } else if columns < 100 {
        16
    } else if columns < 140 {
        24
    } else {
        32
    }
}

/// The fill of cell k of an n-cell bar: the accent, the same in every cell. The logo's spectrum is kept for the
/// mark in the welcome; a bar that is on screen all day stays one calm colour.
fn gradient(p: &Palette) -> &str {
    p.accent
}

/// One context edit, from the share of the window in use before it to the share after (0..1). `note` follows
/// the label once it lands, e.g. "48.2K → ≈9.6K tokens (-80%)"; `by_model` is false when the user edited it.
pub struct Slam {
    pub a: f64,
    pub b: f64,
    pub note: String,
    pub doing: &'static str,
    pub done_label: &'static str,
    t0: Instant,
    /// (columns per frame, rows per frame, life, delay)
    sparks: Vec<(f64, f64, f64, f64)>,
    top_speed: f64,
}

/// Python's `random.Random(44)`, enough of it for the sparks: the 53-bit doubles `random()` yields.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        // MT19937 with the reference implementation's default seed, taken from `random.Random(44)`'s output.
        self.step();
        let bits = (self.0 >> 5) << 26 | (self.0 >> 6) & 0x3ffffff;
        (bits as f64) / (1u64 << 53) as f64
    }

    fn step(&mut self) {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
    }
}

impl Slam {
    pub fn new(before: f64, after: f64, note: &str, by_model: bool) -> Slam {
        let (doing, done_label) = if by_model {
            (
                "The model is editing its own context",
                "The model edited its own context",
            )
        } else {
            ("Loading your edited context", "You edited the context")
        };
        let mut rnd = Rng(44);
        let mut sparks = Vec::with_capacity(24);
        for _ in 0..24 {
            let ang = rnd.next() * 360.0f64.to_radians();
            let v = 0.5 + rnd.next() * 1.2;
            sparks.push((
                ang.cos() * v * 1.3,
                ang.sin() * v * 0.22,
                14.0 + rnd.next() * 16.0,
                rnd.next() * 3.0,
            ));
        }
        let mut slam = Slam {
            a: before.clamp(0.0, 1.0) * 100.0,
            b: after.clamp(0.0, 1.0) * 100.0,
            note: note.to_string(),
            doing,
            done_label,
            t0: Instant::now(),
            sparks,
            top_speed: 1.0,
        };
        let mut top = 0.0f64;
        let mut f = GO as i64;
        while f <= HIT as i64 {
            top = top.max((slam.edge(f as f64) - slam.edge(f as f64 - 1.0)).abs());
            f += 1;
        }
        slam.top_speed = if top == 0.0 { 1.0 } else { top };
        slam
    }

    /// Frames since the bar started moving up: travel, wait, slam, hold and travel back.
    pub fn clock(&self) -> f64 {
        self.t0.elapsed().as_secs_f64() * FPS
    }

    pub fn done(&self) -> bool {
        self.clock() >= TOTAL
    }

    /// The result line, cell for cell as the scrollback prints it once the stage closes.
    pub fn line(&self, p: &Palette) -> Vec<Cell> {
        let mut cells = vec![Cell::new(' '), Cell::fg('◆', p.text), Cell::new(' ')];
        for ch in self.done_label.chars() {
            cells.push(Cell {
                ch,
                fg: Some(p.text.to_string()),
                bg: None,
                bold: true,
            });
        }
        if !self.note.is_empty() {
            for ch in " · ".chars() {
                cells.push(Cell::fg(ch, p.dim));
            }
            for ch in self.note.chars() {
                cells.push(Cell::fg(ch, p.text));
            }
        }
        cells
    }

    /// Where the bar ends at slam frame f (travel excluded), in percent.
    pub fn edge(&self, f: f64) -> f64 {
        if f < ARM {
            return self.a;
        }
        let pull = 2.5f64.min((100.0 - self.a) / 2.0);
        if f < GO {
            return self.a + pull * (1.0 - (1.0 - (f - ARM) / (GO - ARM)).powi(3));
        }
        if f < HIT {
            return self.a + pull + (self.b - self.a - pull) * ((f - GO) / (HIT - GO)).powi(4);
        }
        let t = f - HIT;
        (self.b + 2.6 * (-t / 5.0).exp() * (t * 0.8).sin()).max(0.0)
    }
}

/// n cells filled to pct percent with the gradient, plus the slam's light: heat whitens the fill toward its end,
/// head the end itself, trail lights cells behind a moving edge, glint the cells around it at impact.
/// A line ends on a whole cell; a block bar ends to an eighth of a cell, its edge cell split between the fill
/// (foreground of a partial block) and the track (background).
#[allow(clippy::too_many_arguments)]
pub fn bar(
    pct: f64,
    n: usize,
    p: &Palette,
    heat: f64,
    head: f64,
    trail: f64,
    glint: f64,
    afterglow: f64,
    freed: f64,
    kind: Kind,
) -> Vec<Cell> {
    let accent = gradient(p);
    let n = n.min(MAX_CELLS);
    let mut cells: Vec<Cell> = Vec::with_capacity(n);
    if kind == Kind::Block {
        let ke = (pct / 100.0 * n as f64).max(if pct > 0.25 { 0.125 } else { 0.0 }); // any use at all shows a sliver
        let edge = ((ke.ceil() as i64 - 1).clamp(0, n as i64 - 1)) as usize;
        for k in 0..n {
            let toward = ((k as f64 + 0.5) / ke.max(1.0)).min(1.0);
            let mut fill = style::blend(accent, WHITE, heat * (0.2 + 0.65 * toward * toward));
            if k == edge && head > 0.02 {
                fill = style::blend(&fill, WHITE, head);
            }
            let g = glint * (1.0 - (k as f64 + 0.5 - ke).abs() / 4.0).max(0.0);
            if g > 0.05 {
                fill = style::blend(&fill, WHITE, g);
            }
            let mut track = p.rule.to_string();
            let d = k as f64 + 0.5 - ke;
            if trail > 0.5 && d > 0.0 && d < trail {
                track = style::blend(
                    &track,
                    &style::blend(accent, WHITE, 0.55 + heat * 0.4),
                    (1.0 - d / trail).powf(1.1),
                );
            } else if afterglow > 0.0 && (k as f64) < freed && d > 0.0 {
                track = style::blend(
                    &track,
                    accent,
                    0.4 * afterglow * (1.0 - d / (2.0f64).max((freed - ke) * 0.7)).max(0.0),
                );
            }
            let eighths = ((ke - k as f64).clamp(0.0, 1.0) * 8.0).round() as usize;
            cells.push(if eighths >= 8 {
                Cell {
                    ch: '█',
                    fg: Some(fill),
                    bg: None,
                    bold: false,
                }
            } else if eighths == 0 {
                Cell {
                    ch: '█',
                    fg: Some(track),
                    bg: None,
                    bold: false,
                }
            } else {
                Cell {
                    ch: PARTS[eighths],
                    fg: Some(fill),
                    bg: Some(track),
                    bold: false,
                }
            });
        }
        return cells;
    }
    let ke = pct / 100.0 * n as f64;
    let ek = ((ke as i64).min(n as i64 - 1)).max(0);
    let fr = ke - ke.floor();
    let mut last = if fr >= 0.5 || ke >= n as f64 {
        ek
    } else {
        ek - 1
    };
    if pct < 0.5 {
        last = -1;
    }
    let last = last.max(if pct >= 0.5 { 0 } else { -1 });
    for k in 0..n {
        if (k as i64) <= last {
            let toward = ((k as f64 + 0.5) / ke.max(1.0)).min(1.0);
            let mut c = style::blend(accent, WHITE, heat * (0.2 + 0.65 * toward * toward));
            if k as i64 == last && head > 0.02 {
                c = style::blend(&c, WHITE, head);
            }
            cells.push(Cell {
                ch: '━',
                fg: Some(c),
                bg: None,
                bold: false,
            });
            continue;
        }
        let mut c = p.rule.to_string();
        let d = k as f64 + 0.5 - ke;
        if trail > 0.5 && d < trail {
            c = style::blend(
                &c,
                &style::blend(accent, WHITE, 0.55 + heat * 0.4),
                (1.0 - d / trail).powf(1.1),
            );
        } else if afterglow > 0.0 && (k as f64) < freed {
            c = style::blend(
                &c,
                accent,
                0.4 * afterglow * (1.0 - d / (2.0f64).max((freed - ke) * 0.7)).max(0.0),
            );
        }
        cells.push(Cell {
            ch: '━',
            fg: Some(c),
            bg: None,
            bold: false,
        });
    }
    if glint > 0.05 {
        for (k, cell) in cells.iter_mut().enumerate() {
            let g = glint * (1.0 - (k as f64 + 0.5 - ke).abs() / 4.0).max(0.0);
            if g > 0.05
                && let Some(fg) = cell.fg.clone()
            {
                cell.fg = Some(style::blend(&fg, WHITE, g));
            }
        }
    }
    cells
}

/// The footer's bar at rest, then a space and the percentage.
pub fn footer(level: f64, n: usize, p: &Palette, kind: Kind) -> Vec<Cell> {
    let mut cells = bar(level * 100.0, n, p, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, kind);
    cells.push(Cell::new(' '));
    for ch in format!("{:>3}%", (level * 100.0).round() as i64).chars() {
        cells.push(Cell::fg(ch, p.dim));
    }
    cells
}

/// The rows between the activity line and the input while a slam plays: sparks, the label, the bar, sparks.
/// `origin` is (column, cells) of the bar in the footer, where it travels from and back to.
pub fn stage(
    slam: &Slam,
    width: usize,
    p: &Palette,
    origin: (usize, usize),
    kind: Kind,
) -> Vec<Vec<Cell>> {
    let g = slam.clock();
    let f = g - TRAVEL - WAIT; // the slam's own frame; negative while it waits
    let width = width.min(MAX_CELLS);
    let mut rows: Vec<Vec<Cell>> = vec![vec![Cell::new(' '); width]; STAGE_ROWS];
    let (tx, tn) = (10usize, origin.1); // slides to the left edge; its length never changes
    let (mut pct, mut heat, mut head, mut trail, mut glint, mut afterglow, mut hit) =
        (slam.a, 0.0, 0.0, 0.0, 0.0, 0.0, false);
    let (mut x, n): (usize, usize);
    if g < TRAVEL {
        // rising from the footer
        let u = ease(g / TRAVEL);
        x = (origin.0 as f64 + (tx as f64 - origin.0 as f64) * u).round() as usize;
        n = ((origin.1 as f64 + (tn as f64 - origin.1 as f64) * u).round() as usize).max(4);
    } else if f < END + HOLD {
        // waiting, slamming, then holding the result
        x = tx;
        n = tn;
        hit = f >= HIT;
        let ht = f - HIT;
        pct = slam.edge(f);
        let span = (slam.a / slam.b.max(0.1) - 1.0).max(0.01);
        let fade = if hit {
            (1.0 - ht / (END - HIT - 6.0)).max(0.0)
        } else {
            1.0
        };
        heat = fade
            * if hit {
                (-ht / 14.0).exp()
            } else if f < GO {
                0.12 * ((f - ARM) / (GO - ARM)).clamp(0.0, 1.0)
            } else {
                (slam.a / pct.max(slam.b).max(0.1) - 1.0) / span
            }
            .max(0.0);
        if !hit && f >= GO {
            heat = heat.max(0.12);
        }
        let speed = if hit {
            0.0
        } else {
            (slam.edge(f) - slam.edge(f - 1.0)).abs() / slam.top_speed
        };
        head = fade
            * if hit {
                (-ht / 5.0).exp()
            } else {
                0.3 * ((f - ARM) / (GO - ARM)).clamp(0.0, 1.0) + 0.7 * (speed * 1.5).min(1.0)
            };
        trail = (n as f64 * 0.5).min(speed * n as f64 * 0.6);
        glint = if hit && ht < 9.0 {
            (-ht / 2.2).exp()
        } else {
            0.0
        };
        afterglow = if !hit && f >= GO { 1.0 } else { 0.0 };
    } else {
        // going back down
        let u = ease((g - TRAVEL - WAIT - END - HOLD) / TRAVEL);
        pct = slam.b;
        x = (tx as f64 + (origin.0 as f64 - tx as f64) * u).round() as usize;
        n = ((tn as f64 + (origin.1 as f64 - tn as f64) * u).round() as usize).max(4);
    }
    x = x.min(width.saturating_sub(n.saturating_add(6)));

    let label: Vec<Cell> = if f >= HIT {
        // the result line, the diamond flashing white as it lands
        let mut label = slam.line(p);
        let flash = (-(f - HIT) / 4.0).exp();
        label[1] = Cell {
            ch: '◆',
            fg: Some(style::blend(p.text, style::hot(p), flash)),
            bg: None,
            bold: f - HIT < 12.0,
        };
        label
    } else {
        // under way: a breathing diamond, the words shimmering
        let secs = g / FPS;
        let pulse = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * secs / PULSE).cos();
        let glyph = ['◇', '◈', '◆'][((pulse * 3.0) as usize).min(2)];
        let mut label = vec![
            Cell::new(' '),
            Cell {
                ch: glyph,
                fg: Some(style::blend(p.dim, style::hot(p), 0.2 + 0.8 * pulse)),
                bg: None,
                bold: pulse > 0.66,
            },
            Cell::new(' '),
        ];
        for (ch, colour) in slam
            .doing
            .chars()
            .zip(shimmer(slam.doing.chars().count(), secs, p))
        {
            label.push(Cell::fg(ch, &colour));
        }
        label
    };
    for (i, cell) in label.iter().take(width).enumerate() {
        rows[1][i] = cell.clone();
    }
    if x >= 8 {
        // the label sits where it sits in the footer
        for (i, ch) in "context".chars().enumerate() {
            rows[2][x - 8 + i] = Cell::fg(ch, p.dim);
        }
    }
    for (i, cell) in bar(
        pct,
        n,
        p,
        heat,
        head,
        trail,
        glint,
        afterglow,
        slam.a / 100.0 * n as f64,
        kind,
    )
    .into_iter()
    .enumerate()
    {
        if x + i < width {
            rows[2][x + i] = cell;
        }
    }
    let number = format!("{:>3}%", pct.round() as i64);
    for (i, ch) in number.chars().enumerate() {
        if x + n + 1 + i < width {
            rows[2][x + n + 1 + i] = Cell {
                ch,
                fg: Some(style::blend(p.dim, style::hot(p), heat)),
                bg: None,
                bold: heat > 0.3,
            };
        }
    }

    if hit {
        // sparks: round font dots with a short fading tail
        let ht = f - HIT;
        let tip = x as f64 + slam.b / 100.0 * n as f64;
        let mut lit_at: std::collections::HashMap<(i64, i64), (f64, char)> =
            std::collections::HashMap::new();
        for &(vx, vy, life, delay) in &slam.sparks {
            let lt = ht - delay;
            if lt < 0.5 || lt > life {
                continue;
            }
            for (back, dim) in [(0.0, 1.0), (1.0, 0.5), (2.0, 0.22)] {
                let u = lt - back;
                if u < 0.0 {
                    continue;
                }
                let k = (1.0 - 0.86f64.powf(u)) / 0.14;
                let sx = tip + vx * k;
                let sy = 2.5 + vy * k + 0.006 * u * u;
                let (cx, cy) = (sx as i64, sy.floor() as i64);
                if !(0..STAGE_ROWS as i64).contains(&cy) || !(0..width as i64).contains(&cx) {
                    continue;
                }
                let lit = (1.0 - lt / life) * dim;
                let glyph = if (sy - cy as f64) < 0.36 {
                    '˙'
                } else if (sy - cy as f64) < 0.64 {
                    '·'
                } else {
                    '.'
                };
                if lit > lit_at.get(&(cx, cy)).map_or(0.0, |v| v.0) {
                    lit_at.insert((cx, cy), (lit, glyph));
                }
            }
        }
        let text_end = label.len() as i64 + 1;
        for (&(cx, cy), &(lit, glyph)) in &lit_at {
            let (cx, cy) = (cx as usize, cy as usize);
            if rows[cy][cx].ch == ' ' && !(cy == 1 && (cx as i64) < text_end) {
                // never between the label's words
                let dim = style::blend(p.rule, p.accent, 0.4);
                let bright = style::blend(p.accent, style::hot(p), lit);
                rows[cy][cx] = Cell {
                    ch: glyph,
                    fg: Some(style::blend(&dim, &bright, 0.3 + 0.7 * lit)),
                    bg: None,
                    bold: lit > 0.7,
                };
            }
        }
        if ht < 8.0 {
            // the impact shakes the stage by a column
            let mut rnd = Rng(f as u64);
            let shake =
                (((rnd.next() - 0.5) * 3.2 * (-ht / 3.5).exp()).round() as i64).clamp(-1, 1);
            for row in rows.iter_mut() {
                if shake > 0 {
                    row.insert(0, Cell::new(' '));
                    row.pop();
                } else if shake < 0 {
                    row.remove(0);
                    row.push(Cell::new(' '));
                }
            }
        }
    }
    rows
}
