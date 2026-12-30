//! Deterministic frame-stepped visual effects (`diff sweep` and `status
//! shimmer`) over the inline cell-grid [`super::viewport::Buffer`].
//!
//! Gated behind `effects_enabled` (`interactive && !plain && colors_enabled`),
//! so plain mode, `NO_COLOR`, and non-TTY streams pay zero cost.

use super::viewport::{Buffer, CellColor, Rect, Style};
use std::collections::BTreeMap;
use std::time::Duration;

/// Logical slot for active effects so triggering a new sweep or shimmer on the
/// same slot replaces the previous one cleanly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EffectKey {
    DiffSweep,
    StatusShimmer,
}

#[derive(Clone, Copy, Debug)]
enum EffectKind {
    DiffSweep,
    StatusShimmer,
}

#[derive(Clone, Copy, Debug)]
struct ActiveEffect {
    kind: EffectKind,
    area: Rect,
    elapsed: Duration,
    duration: Duration,
}

/// Manages active terminal cell effects.
#[derive(Clone, Debug)]
pub struct EffectManager {
    effects_enabled: bool,
    active: BTreeMap<EffectKey, ActiveEffect>,
}

impl EffectManager {
    pub fn new(effects_enabled: bool) -> Self {
        Self {
            effects_enabled,
            active: BTreeMap::new(),
        }
    }

    pub fn detect(interactive: bool, plain: bool) -> Self {
        Self::new(interactive && !plain && console::colors_enabled())
    }

    pub fn is_enabled(&self) -> bool {
        self.effects_enabled
    }

    pub fn has_active_effects(&self) -> bool {
        self.effects_enabled && !self.active.is_empty()
    }

    /// Trigger a left-to-right emerald/cyan highlight sweep across newly shown
    /// diff rows in `area`.
    pub fn trigger_diff_sweep(&mut self, area: Rect) {
        if !self.effects_enabled || area.is_empty() {
            return;
        }
        self.active.insert(
            EffectKey::DiffSweep,
            ActiveEffect {
                kind: EffectKind::DiffSweep,
                area,
                elapsed: Duration::ZERO,
                duration: Duration::from_millis(750),
            },
        );
    }

    /// Trigger a cyan -> violet -> emerald gradient shimmer across `area`.
    pub fn trigger_status_shimmer(&mut self, area: Rect) {
        if !self.effects_enabled || area.is_empty() {
            return;
        }
        self.active.insert(
            EffectKey::StatusShimmer,
            ActiveEffect {
                kind: EffectKind::StatusShimmer,
                area,
                elapsed: Duration::ZERO,
                duration: Duration::from_millis(2400),
            },
        );
    }

    /// Advance all active effects by `elapsed` and apply cell style mutations
    /// to `buf`. Expired effects are removed automatically.
    pub fn tick_and_render(&mut self, elapsed: Duration, buf: &mut Buffer) {
        if !self.effects_enabled || self.active.is_empty() {
            return;
        }
        let mut finished = Vec::new();
        for (&key, effect) in &mut self.active {
            effect.elapsed = effect.elapsed.saturating_add(elapsed);
            let progress = if effect.duration.is_zero() {
                1.0
            } else {
                (effect.elapsed.as_secs_f32() / effect.duration.as_secs_f32()).clamp(0.0, 1.0)
            };
            match effect.kind {
                EffectKind::DiffSweep => apply_diff_sweep(effect.area, progress, buf),
                EffectKind::StatusShimmer => apply_status_shimmer(effect.area, progress, buf),
            }
            if effect.elapsed >= effect.duration {
                finished.push(key);
            }
        }
        for key in finished {
            self.active.remove(&key);
        }
    }
}

fn apply_diff_sweep(area: Rect, progress: f32, buf: &mut Buffer) {
    let clipped = buf.area.intersection(area);
    if clipped.is_empty() {
        return;
    }
    let span = f32::from(clipped.width).max(1.0);
    let head = progress * (span + 6.0);
    for y in clipped.y..clipped.bottom() {
        for x in clipped.x..clipped.right() {
            let offset = f32::from(x - clipped.x);
            let dist = (head - offset).abs();
            if dist <= 4.0 {
                let intensity = 1.0 - (dist / 4.0);
                let bg = lerp_rgb((14, 19, 27), (26, 66, 48), intensity);
                if let Some(cell) = buf.cell_mut(x, y) {
                    cell.style = cell.style.patch(Style::default().bg(bg));
                }
            }
        }
    }
}

fn apply_status_shimmer(area: Rect, progress: f32, buf: &mut Buffer) {
    let clipped = buf.area.intersection(area);
    if clipped.is_empty() {
        return;
    }
    let stops = [
        (125, 207, 255), // #7dcfff cyan
        (167, 139, 250), // #a78bfa violet
        (52, 211, 153),  // #34d399 emerald
        (125, 207, 255), // #7dcfff cyan
    ];
    let width = f32::from(clipped.width).max(1.0);
    for y in clipped.y..clipped.bottom() {
        for x in clipped.x..clipped.right() {
            let phase = (f32::from(x - clipped.x) / width + progress * 2.0) % 1.0;
            let scaled = phase * 3.0;
            let idx = (scaled.floor() as usize).min(2);
            let frac = scaled - scaled.floor();
            let fg = lerp_rgb(stops[idx], stops[idx + 1], frac);
            if let Some(cell) = buf.cell_mut(x, y)
                && !cell.symbol.trim().is_empty()
            {
                cell.style = cell.style.patch(Style::default().fg(fg));
            }
        }
    }
}

fn lerp_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> CellColor {
    let t = t.clamp(0.0, 1.0);
    let mix = |u: u8, v: u8| -> u8 {
        let uf = f32::from(u);
        let vf = f32::from(v);
        (uf + (vf - uf) * t).round().clamp(0.0, 255.0) as u8
    };
    CellColor::Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enabled_effects_mutate_buffer_cells_and_expire_deterministically() {
        let area = Rect::new(0, 0, 20, 3);
        let mut buf = Buffer::empty(area);
        buf.set_string(0, 0, "+ let x = 1;", Style::default());
        buf.set_string(0, 2, "Streaming status", Style::default());

        let mut fx = EffectManager::new(true);
        fx.trigger_diff_sweep(Rect::new(0, 0, 20, 1));
        fx.trigger_status_shimmer(Rect::new(0, 2, 20, 1));
        assert!(fx.has_active_effects());

        fx.tick_and_render(Duration::from_millis(120), &mut buf);
        assert!(
            (0..20).any(|x| buf.cell(x, 0).unwrap().style.bg.is_some()),
            "diff sweep should paint cell background"
        );
        assert!(
            (0..16).any(|x| buf.cell(x, 2).unwrap().style.fg.is_some()),
            "status shimmer should tint non-empty status cells"
        );

        // Stepping past durations completes and removes active effects.
        fx.tick_and_render(Duration::from_millis(800), &mut buf);
        assert!(fx.active.contains_key(&EffectKey::StatusShimmer));
        assert!(!fx.active.contains_key(&EffectKey::DiffSweep));

        fx.tick_and_render(Duration::from_millis(2000), &mut buf);
        assert!(!fx.has_active_effects());
    }

    #[test]
    fn disabled_effects_are_a_zero_cost_noop() {
        let area = Rect::new(0, 0, 20, 2);
        let mut buf = Buffer::empty(area);
        buf.set_string(0, 0, "+ line", Style::default());
        buf.set_string(0, 1, "status", Style::default());
        let snapshot = buf.clone();

        let mut fx = EffectManager::new(false);
        fx.trigger_diff_sweep(Rect::new(0, 0, 20, 1));
        fx.trigger_status_shimmer(Rect::new(0, 1, 20, 1));
        assert!(!fx.has_active_effects());
        fx.tick_and_render(Duration::from_millis(200), &mut buf);
        assert_eq!(buf, snapshot);
    }
}
