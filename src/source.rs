use wlcast_atlas::AtlasSnapshot;
use wlcast_proto::{C2S, S2C};

/// Abstraction over a multi-window frame & event source (synthetic demo, X11 Composite, or Wayland/Smithay).
pub trait WindowSource: Send {
    /// Initial window creation & layout messages sent when a client connects.
    fn initial_messages(&self) -> Vec<S2C>;

    /// Poll window events, capture dirty windows into the atlas, and return protocol updates + current snapshot.
    fn step_frame(&mut self) -> (Vec<S2C>, AtlasSnapshot);

    /// Contiguous RGBA8888 pixel buffer of the full texture atlas.
    fn atlas_rgba(&self) -> &[u8];

    /// Atlas pixel dimensions `(width, height)`.
    fn atlas_dims(&self) -> (usize, usize);

    /// Handle an incoming client-to-server input or window-management message.
    fn handle_input(&mut self, msg: C2S) -> Vec<S2C>;

    /// Returns true if atlas pixels or layout changed since the last call, resetting the flag.
    fn take_dirty(&mut self) -> bool {
        true
    }
}
