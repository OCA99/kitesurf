// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Oversized SVG pattern tiles replay as clipped vector tiles instead of dropping
//! the fill, and deeply nested acyclic patterns stay within the shared depth cap.

fn render_rgba(html: &str, width: u32, height: u32) -> Vec<u8> {
    let png = crate::paint::screenshot::ks_render_html_to_png(
        html,
        "https://test.example/",
        width,
        height,
    );
    let decoder = png::Decoder::new(std::io::Cursor::new(&png[..]));
    let mut reader = decoder.read_info().expect("png info");
    let mut pixels = vec![0u8; reader.output_buffer_size().expect("pixel buffer size")];
    let info = reader.next_frame(&mut pixels).expect("png frame");
    pixels.truncate(info.line_size * info.height as usize);
    pixels
}

fn opaque_red_pixels(pixels: &[u8]) -> usize {
    pixels
        .chunks_exact(4)
        .filter(|p| p[0] == 255 && p[1] == 0 && p[2] == 0 && p[3] == 255)
        .count()
}

#[test]
fn oversized_pattern_tile_falls_back_to_clipped_vector_replay() {
    let html = r##"<!doctype html><html><head><style>
      html, body { margin: 0; background: #ffffff; }
    </style></head><body>
    <svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
      <defs><pattern id="p" patternUnits="userSpaceOnUse" width="3000" height="3000">
        <rect width="3000" height="3000" fill="red"/>
      </pattern></defs>
      <rect width="100" height="100" fill="url(#p)"/>
    </svg>
    </body></html>"##;
    let pixels = render_rgba(html, 100, 100);
    let red = opaque_red_pixels(&pixels);
    assert_eq!(
        red,
        100 * 100,
        "oversized pattern fill rendered {red} opaque red pixels, not 10000"
    );
}

#[test]
fn five_nested_acyclic_patterns_render_their_innermost_fill() {
    let html = r##"<!doctype html><html><head><style>
      html, body { margin: 0; background: #ffffff; }
    </style></head><body>
    <svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
      <defs>
        <pattern id="p1" patternUnits="userSpaceOnUse" width="10" height="10">
          <rect width="10" height="10" fill="url(#p2)"/>
        </pattern>
        <pattern id="p2" patternUnits="userSpaceOnUse" width="10" height="10">
          <rect width="10" height="10" fill="url(#p3)"/>
        </pattern>
        <pattern id="p3" patternUnits="userSpaceOnUse" width="10" height="10">
          <rect width="10" height="10" fill="url(#p4)"/>
        </pattern>
        <pattern id="p4" patternUnits="userSpaceOnUse" width="10" height="10">
          <rect width="10" height="10" fill="url(#p5)"/>
        </pattern>
        <pattern id="p5" patternUnits="userSpaceOnUse" width="10" height="10">
          <rect width="10" height="10" fill="red"/>
        </pattern>
      </defs>
      <rect width="100" height="100" fill="url(#p1)"/>
    </svg>
    </body></html>"##;
    let pixels = render_rgba(html, 100, 100);
    let red = opaque_red_pixels(&pixels);
    assert!(
        red > 9_500,
        "five-deep nested pattern rendered {red} opaque red pixels"
    );
    let center = (50 * 100 + 50) * 4;
    assert_eq!(
        &pixels[center..center + 4],
        &[255, 0, 0, 255],
        "center pixel of nested pattern fill is not red"
    );
}
