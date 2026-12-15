//! Ember cursor. Logical coordinates start at the upper left.
pub const SIZE: u32 = 32;
pub const HOTSPOT: (u32, u32) = (3, 3);

/// Encoded transparent PNGs at 1×, 2× and 3×.
pub const EMBER: [&[u8]; 3] = [
    include_bytes!("ember-32.png"),
    include_bytes!("ember-64.png"),
    include_bytes!("ember-96.png"),
];
