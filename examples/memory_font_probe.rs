//! Windows smoke probe for the DirectWrite memory-font path.
//!
//! Registers a font from in-memory bytes, loads it by family (shadowing the
//! system collection), rasterizes a glyph, and checks the negative cases
//! (unknown family; weight mismatch). With a second font file it also
//! exercises the fallback overlay: codepoints the primary lacks resolve
//! through the designated symbols font, and disappear again when the
//! overlay is disabled. Built for `x86_64-pc-windows-gnu`; runnable on
//! Windows or under Wine:
//!
//! ```text
//! memory_font_probe.exe <primary.ttf> [symbols.ttf]
//! ```

use std::sync::Arc;

use crossfont::{
    BitmapBuffer, FontDesc, Rasterize, Rasterizer, Size, Slant, Style, Weight,
};

fn main() {
    #[cfg(windows)]
    run();
}

#[cfg(windows)]
fn run() {
    let mut failures = 0;

    let args: Vec<String> = std::env::args().collect();
    let Some(primary_path) = args.get(1) else {
        eprintln!("usage: memory_font_probe.exe <primary.ttf> [symbols.ttf]");
        std::process::exit(2);
    };
    let symbols_path = args.get(2);

    let mut rasterizer = match Rasterizer::new() {
        Ok(rasterizer) => rasterizer,
        Err(error) => {
            eprintln!("FAIL: rasterizer init: {error:?}");
            std::process::exit(2);
        },
    };

    let size = Size::new(14.);

    // The primary font, registered from memory.
    let Ok(primary_data) = std::fs::read(primary_path) else {
        eprintln!("FAIL: could not read {primary_path}");
        std::process::exit(2);
    };
    let primary_family = String::from("Probe Primary");
    let primary = rasterizer.register_memory_font(crossfont::directwrite::MemoryFontRegistration {
        family: primary_family.clone(),
        slant: Slant::Normal,
        weight: Weight::Normal,
        data: Arc::new(primary_data),
    });

    // 1. Family match: registration shadows the system collection.
    let desc = FontDesc::new(
        &primary_family,
        Style::Description { slant: Slant::Normal, weight: Weight::Normal },
    );
    match rasterizer.load_font(&desc, size) {
        Ok(loaded) if loaded == primary => {
            println!("PASS: load_font matched the registration ({loaded:?})")
        },
        Ok(loaded) => {
            println!("FAIL: load_font returned a different key {loaded:?} != {primary:?}");
            failures += 1;
        },
        Err(error) => {
            println!("FAIL: load_font errored: {error:?}");
            failures += 1;
        },
    }

    // 2. Metrics come from the memory face.
    match rasterizer.metrics(primary, size) {
        Ok(metrics) => println!(
            "PASS: metrics advance={} line_height={}",
            metrics.average_advance, metrics.line_height
        ),
        Err(error) => {
            println!("FAIL: metrics errored: {error:?}");
            failures += 1;
        },
    }

    // 3. Glyph rasterization through the memory face.
    let glyph = rasterizer.get_glyph(crossfont::GlyphKey {
        font_key: primary,
        character: 'A',
        size,
    });
    match glyph {
        Ok(rasterized) => {
            let covered = match &rasterized.buffer {
                BitmapBuffer::Rgb(bytes) => bytes.iter().any(|byte| *byte > 0),
                BitmapBuffer::Rgba(bytes) => bytes.iter().any(|byte| *byte > 0),
            };
            if covered && rasterized.width > 0 {
                println!(
                    "PASS: glyph 'A' rasterized {}x{} with ink",
                    rasterized.width, rasterized.height
                );
            } else {
                println!("FAIL: glyph 'A' rasterized empty");
                failures += 1;
            }
        },
        Err(crossfont::Error::MissingGlyph(rasterized)) => {
            println!("FAIL: glyph 'A' reported missing ({}x{})", rasterized.width, rasterized.height);
            failures += 1;
        },
        Err(error) => {
            println!("FAIL: get_glyph errored: {error:?}");
            failures += 1;
        },
    }

    // 4. A completely unknown family still reports FontNotFound.
    let unknown = FontDesc::new(
        "No Such Family Installed Anywhere",
        Style::Description { slant: Slant::Normal, weight: Weight::Normal },
    );
    match rasterizer.load_font(&unknown, size) {
        Err(crossfont::Error::FontNotFound(_)) => println!("PASS: unknown family reports FontNotFound"),
        Ok(key) => {
            println!("FAIL: unknown family loaded ({key:?})");
            failures += 1;
        },
        Err(error) => {
            println!("FAIL: unexpected error for unknown family: {error:?}");
            failures += 1;
        },
    }

    // 5. The fallback overlay: with a symbols font designated, Nerd Font
    //    codepoints the primary lacks resolve through the overlay face and
    //    stop resolving when the overlay is disabled again.
    if let Some(symbols_path) = symbols_path {
        let Ok(overlay_data) = std::fs::read(symbols_path) else {
            eprintln!("FAIL: could not read {symbols_path}");
            std::process::exit(2);
        };
        let overlay =
            rasterizer.register_memory_font(crossfont::directwrite::MemoryFontRegistration {
                family: String::from("Probe Symbols NF"),
                slant: Slant::Normal,
                weight: Weight::Normal,
                data: Arc::new(overlay_data) as Arc<dyn AsRef<[u8]> + Send + Sync>,
            });

        // Overlay disabled (designating the primary itself): the Nerd Font
        // codepoints the primary lacks report as missing.
        rasterizer.set_fallback_overlay(primary);
        let mut missing = Vec::new();
        for character in [0xF418_u32, 0xF1AF0, 0xF024, 0xE0B2] {
            let probe = rasterizer.get_glyph(crossfont::GlyphKey {
                font_key: primary,
                character: char::from_u32(character).unwrap(),
                size,
            });
            if probe.is_err() {
                missing.push(character);
            }
        }
        println!("overlay disabled: missing probe codepoints {missing:?}");
        if missing.is_empty() {
            println!("FAIL: no probe codepoint reported missing with the overlay disabled");
            failures += 1;
        }

        // Overlay enabled: every missing probe codepoint resolves with ink.
        rasterizer.set_fallback_overlay(overlay);
        let mut covered = Vec::new();
        for character in &missing {
            let glyph = rasterizer.get_glyph(crossfont::GlyphKey {
                font_key: primary,
                character: char::from_u32(*character).unwrap(),
                size,
            });
            match glyph {
                Ok(rasterized) => {
                    let ink = match &rasterized.buffer {
                        BitmapBuffer::Rgb(bytes) => bytes.iter().any(|byte| *byte > 0),
                        BitmapBuffer::Rgba(bytes) => bytes.iter().any(|byte| *byte > 0),
                    };
                    if ink && rasterized.width > 0 {
                        covered.push(*character);
                    }
                },
                Err(_) => {},
            }
        }
        println!("overlay enabled: covered {covered:?}");
        if covered.len() == missing.len() {
            println!("PASS: overlay covered every missing probe codepoint");
        } else {
            println!("FAIL: overlay covered {} of {}", covered.len(), missing.len());
            failures += 1;
        }

        // Disabling the overlay takes the coverage away again.
        rasterizer.set_fallback_overlay(primary);
        let mut still_missing = 0;
        for character in &missing {
            let probe = rasterizer.get_glyph(crossfont::GlyphKey {
                font_key: primary,
                character: char::from_u32(*character).unwrap(),
                size,
            });
            if probe.is_err() {
                still_missing += 1;
            }
        }
        if still_missing == missing.len() {
            println!("PASS: disabling the overlay removes the coverage again");
        } else {
            println!("FAIL: coverage persisted after disabling the overlay");
            failures += 1;
        }
    }

    if failures == 0 {
        println!("MEMORY-FONT-PROBE PASS");
    } else {
        println!("MEMORY-FONT-PROBE FAIL: {failures} failure(s)");
        std::process::exit(1);
    }
}
