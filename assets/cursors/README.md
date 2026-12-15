# Ember cursor

![Ember orange pointer](ember-96.png)

[Ember’s editable SVG](ember.svg) uses a dark outline and white outer edge to keep the tip visible on light and dark backgrounds.

| Scale | Transparent PNG | Hotspot in pixels |
| --- | --- | --- |
| 1× | [32 × 32](ember-32.png) | (3, 3) |
| 2× | [64 × 64](ember-64.png) | (6, 6) |
| 3× | [96 × 96](ember-96.png) | (9, 9) |

## Rust integration

From a client entry point in `clients/<platform>/src/`, include the assets at compile time.

```rust
#[path = "../../../assets/cursors/mod.rs"]
mod cursors;

fn main() {
    let retina_png = cursors::EMBER[1];
    assert!(retina_png.starts_with(b"\x89PNG"));
    assert_eq!(cursors::SIZE, 32);
    assert_eq!(cursors::HOTSPOT, (3, 3));
}
```

Display Ember at 32 × 32 logical points. For an overlay, subtract the hotspot from the pointer position to find the image’s upper-left corner. Use the table when positioning in physical pixels. Decode the PNG first if the renderer expects raw RGBA.
