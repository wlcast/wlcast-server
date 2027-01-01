use std::collections::HashMap;
use std::time::{Duration, Instant};

use wlcast_atlas::{AtlasSnapshot, SlackShelfAtlas};
use wlcast_proto::{AtlasSlot, C2S, S2C, WindowKind, WindowMeta, WindowMetaPatch};

use crate::source::WindowSource;

#[derive(Debug, Clone)]
struct DemoWindow {
    meta: WindowMeta,
    visible: bool,
    last_click: Option<(f32, f32, Instant)>,
    click_count: u32,
}

/// M0 synthetic multi-window generator:
/// Produces 2 persistent animated windows + 1 periodic popup window and composites them
/// onto a single RGBA atlas buffer using `SlackShelfAtlas`.
pub struct DemoScene {
    atlas: SlackShelfAtlas,
    windows: HashMap<u32, DemoWindow>,
    atlas_rgba: Vec<u8>,
    frame_idx: u64,
    start: Instant,
    total_clicks: u64,
    last_pointer: (u32, f32, f32),
}

impl DemoScene {
    pub fn new(atlas_w: u16, atlas_h: u16) -> Self {
        let now = Instant::now();
        let mut atlas = SlackShelfAtlas::new(atlas_w, atlas_h, Duration::from_secs(5));
        let mut windows = HashMap::new();

        let w1 = WindowMeta {
            win_id: 1,
            kind: WindowKind::Toplevel,
            parent_id: None,
            rel_x: 120,
            rel_y: 120,
            w: 480,
            h: 320,
            scale: 1.0,
            title: "Seam Demo · Chat".into(),
            app_id: "seam.demo.chat".into(),
            accept_focus: true,
            input_region: None,
            decorated: true,
        };
        let w2 = WindowMeta {
            win_id: 2,
            kind: WindowKind::Toplevel,
            parent_id: None,
            rel_x: 640,
            rel_y: 160,
            w: 360,
            h: 260,
            scale: 1.0,
            title: "Seam Demo · Media".into(),
            app_id: "seam.demo.media".into(),
            accept_focus: true,
            input_region: None,
            decorated: true,
        };
        let w3 = WindowMeta {
            win_id: 3,
            kind: WindowKind::Popup,
            parent_id: Some(1),
            rel_x: 240,
            rel_y: 260,
            w: 260,
            h: 180,
            scale: 1.0,
            title: "Seam Demo · Popup".into(),
            app_id: "seam.demo.popup".into(),
            accept_focus: false,
            input_region: None,
            decorated: false,
        };

        let _ = atlas.upsert_window(w1.win_id, w1.w, w1.h, now);
        let _ = atlas.upsert_window(w2.win_id, w2.w, w2.h, now);

        windows.insert(
            1,
            DemoWindow {
                meta: w1,
                visible: true,
                last_click: None,
                click_count: 0,
            },
        );
        windows.insert(
            2,
            DemoWindow {
                meta: w2,
                visible: true,
                last_click: None,
                click_count: 0,
            },
        );
        windows.insert(
            3,
            DemoWindow {
                meta: w3,
                visible: false,
                last_click: None,
                click_count: 0,
            },
        );

        let atlas_rgba = vec![0u8; atlas_w as usize * atlas_h as usize * 4];
        Self {
            atlas,
            windows,
            atlas_rgba,
            frame_idx: 0,
            start: now,
            total_clicks: 0,
            last_pointer: (1, 0.0, 0.0),
        }
    }

    pub fn initial_messages(&self) -> Vec<S2C> {
        let mut msgs = Vec::new();
        let mut ids: Vec<u32> = self.windows.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            if let Some(w) = self.windows.get(&id) {
                if w.visible {
                    msgs.push(S2C::WindowCreate(w.meta.clone()));
                }
            }
        }
        let snap = self.atlas.snapshot();
        msgs.push(S2C::AtlasLayout {
            epoch: snap.epoch,
            atlas_w: snap.atlas_w,
            atlas_h: snap.atlas_h,
            slots: snap.slots,
        });
        msgs
    }

    pub fn on_pointer_button(&mut self, win_id: u32, x: f32, y: f32, pressed: bool) {
        if !pressed {
            return;
        }
        self.total_clicks += 1;
        if let Some(win) = self.windows.get_mut(&win_id) {
            win.click_count += 1;
            win.last_click = Some((x, y, Instant::now()));
        }
    }

    pub fn on_window_resize(&mut self, win_id: u32, w: u16, h: u16) -> Vec<S2C> {
        let now = Instant::now();
        let w = w.clamp(120, 960);
        let h = h.clamp(90, 640);
        let mut events = Vec::new();
        if let Some(win) = self.windows.get_mut(&win_id) {
            if win.meta.w != w || win.meta.h != h {
                win.meta.w = w;
                win.meta.h = h;
                if let Ok(true) = self.atlas.upsert_window(win_id, w, h, now) {
                    let snap = self.atlas.snapshot();
                    events.push(S2C::AtlasLayout {
                        epoch: snap.epoch,
                        atlas_w: snap.atlas_w,
                        atlas_h: snap.atlas_h,
                        slots: snap.slots,
                    });
                }
            }
        }
        events
    }

    pub fn total_clicks(&self) -> u64 {
        self.total_clicks
    }

    /// Advance animation by one frame, optionally mutating window sizes / popup visibility
    /// to exercise `SlackShelfAtlas` and `layout_epoch` frame-sync.
    pub fn step_frame(&mut self) -> (Vec<S2C>, AtlasSnapshot) {
        let now = Instant::now();
        self.frame_idx += 1;
        let elapsed_secs = now.saturating_duration_since(self.start).as_secs();
        let mut events = Vec::new();
        let mut layout_changed = false;

        // Every 4 seconds toggle window 2 size between 360x260 and 420x300 (exercises resize + epoch).
        let target_w2 = if (elapsed_secs / 4) % 2 == 0 {
            (360u16, 260u16)
        } else {
            (420u16, 300u16)
        };
        if let Some(w2) = self.windows.get_mut(&2) {
            if (w2.meta.w, w2.meta.h) != target_w2 {
                w2.meta.w = target_w2.0;
                w2.meta.h = target_w2.1;
                if let Ok(true) = self.atlas.upsert_window(2, target_w2.0, target_w2.1, now) {
                    layout_changed = true;
                }
                events.push(S2C::WindowUpdate(WindowMetaPatch {
                    win_id: 2,
                    rel_x: None,
                    rel_y: None,
                    w: Some(target_w2.0),
                    h: Some(target_w2.1),
                    scale: None,
                    title: None,
                }));
            }
        }

        // Toggle popup window 3 every 5 seconds (exercises create/destroy + TTL slot reuse).
        let want_w3 = (elapsed_secs / 5) % 2 == 1;
        if let Some(w3) = self.windows.get_mut(&3) {
            if w3.visible != want_w3 {
                w3.visible = want_w3;
                if want_w3 {
                    match self.atlas.upsert_window(3, w3.meta.w, w3.meta.h, now) {
                        Ok(true) => layout_changed = true,
                        Ok(false) => {}
                        Err(e) => tracing::warn!("atlas upsert popup window 3 failed: {e}"),
                    }
                    events.push(S2C::WindowCreate(w3.meta.clone()));
                } else {
                    if self.atlas.hide_window(3, now) {
                        layout_changed = true;
                    }
                    events.push(S2C::WindowDestroy { win_id: 3 });
                }
            }
        }

        let snap = self.atlas.snapshot();
        if layout_changed {
            events.push(S2C::AtlasLayout {
                epoch: snap.epoch,
                atlas_w: snap.atlas_w,
                atlas_h: snap.atlas_h,
                slots: snap.slots.clone(),
            });
        }

        self.render_atlas(&snap, now);
        (events, snap)
    }

    pub fn atlas_rgba(&self) -> &[u8] {
        &self.atlas_rgba
    }

    pub fn atlas_dims(&self) -> (usize, usize) {
        let (w, h) = self.atlas.dimensions();
        (w as usize, h as usize)
    }
}

impl WindowSource for DemoScene {
    fn initial_messages(&self) -> Vec<S2C> {
        DemoScene::initial_messages(self)
    }

    fn step_frame(&mut self) -> (Vec<S2C>, AtlasSnapshot) {
        DemoScene::step_frame(self)
    }

    fn atlas_rgba(&self) -> &[u8] {
        DemoScene::atlas_rgba(self)
    }

    fn atlas_dims(&self) -> (usize, usize) {
        DemoScene::atlas_dims(self)
    }

    fn handle_input(&mut self, msg: C2S) -> Vec<S2C> {
        match msg {
            C2S::PointerMove { win_id, x, y } => {
                self.last_pointer = (win_id, x, y);
                Vec::new()
            }
            C2S::PointerButton {
                win_id,
                button,
                pressed,
            } => {
                let (px, py) = if self.last_pointer.0 == win_id {
                    (self.last_pointer.1, self.last_pointer.2)
                } else {
                    (60.0, 60.0)
                };
                self.on_pointer_button(win_id, px, py, pressed);
                tracing::info!(
                    "pointer button win={win_id} btn={button} pressed={pressed} at=({px:.1},{py:.1}) total_clicks={}",
                    self.total_clicks()
                );
                Vec::new()
            }
            C2S::WindowResize { win_id, w, h, .. } => self.on_window_resize(win_id, w, h),
            _ => Vec::new(),
        }
    }
}

impl DemoScene {
    fn render_atlas(&mut self, snap: &AtlasSnapshot, now: Instant) {
        let aw = snap.atlas_w as usize;
        // Clear to dark neutral background.
        self.atlas_rgba.fill(24);
        for slot in &snap.slots {
            if let Some(win) = self.windows.get(&slot.win_id) {
                render_window_into_atlas(
                    &mut self.atlas_rgba,
                    aw,
                    slot,
                    win,
                    self.frame_idx,
                    now,
                );
            }
        }
    }
}

fn render_window_into_atlas(
    atlas: &mut [u8],
    atlas_w: usize,
    slot: &AtlasSlot,
    win: &DemoWindow,
    frame: u64,
    now: Instant,
) {
    let sx = slot.x as usize;
    let sy = slot.y as usize;
    let sw = slot.w as usize;
    let sh = slot.h as usize;

    // Distinct palette per window so any cross-window bleed is immediately obvious.
    let (base_r, base_g, base_b, accent_r, accent_g, accent_b) = match slot.win_id {
        1 => (28u8, 42u8, 74u8, 96u8, 195u8, 255u8),   // Deep blue + cyan
        2 => (24u8, 62u8, 46u8, 125u8, 240u8, 150u8),  // Forest green + mint
        _ => (78u8, 34u8, 56u8, 255u8, 180u8, 96u8),   // Plum + amber
    };

    let bx = ((frame * 4) as usize) % sw.saturating_sub(48).max(1);
    let by = ((frame * 3) as usize) % sh.saturating_sub(48).max(1);

    let click_flash = win.last_click.and_then(|(cx, cy, t)| {
        let age = now.saturating_duration_since(t).as_millis();
        if age < 600 {
            Some((cx as isize, cy as isize))
        } else {
            None
        }
    });

    for y in 0..sh {
        let row_off = ((sy + y) * atlas_w + sx) * 4;
        for x in 0..sw {
            let mut r = base_r.saturating_add(((x * 40) / sw.max(1)) as u8);
            let mut g = base_g.saturating_add(((y * 40) / sh.max(1)) as u8);
            let mut b = base_b;

            // Crisp 2px window border
            if x < 2 || y < 2 || x + 2 >= sw || y + 2 >= sh {
                r = accent_r;
                g = accent_g;
                b = accent_b;
            } else if x >= bx && x < bx + 48 && y >= by && y < by + 48 {
                // Moving square
                r = accent_r;
                g = accent_g;
                b = accent_b;
            } else if (x / 32 + y / 32) % 2 == 0 {
                // Subtle checker grid
                r = r.saturating_add(10);
                g = g.saturating_add(10);
                b = b.saturating_add(10);
            }

            if let Some((cx, cy)) = click_flash {
                let dx = x as isize - cx;
                let dy = y as isize - cy;
                if dx * dx + dy * dy <= 24 * 24 {
                    r = 255;
                    g = 245;
                    b = 120;
                }
            }

            let off = row_off + x * 4;
            if off + 3 < atlas.len() {
                atlas[off] = r;
                atlas[off + 1] = g;
                atlas[off + 2] = b;
                atlas[off + 3] = 255;
            }
        }
    }
}
