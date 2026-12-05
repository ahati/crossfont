//! Windows smoke probe for the DirectWrite memory-font path.
//!
//! Registers a font from in-memory bytes, loads it by family, rasterizes a
//! glyph, and checks the negative cases (unknown family; weight mismatch).
//! Built for `x86_64-pc-windows-gnu`; runnable on Windows or under Wine:
//!
//! ```text
//! memory_font_probe.exe <path-to-ttf>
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

    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: memory_font_probe.exe <font.ttf>");
        std::process::exit(2);
    };
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(error) => {
            eprintln!("FAIL: could not read {path}: {error}");
            std::process::exit(2);
        },
    };
    println!("font file: {} bytes", data.len());

    const FAMILY: &str = "TestEmbed Font";
    let mut rasterizer = match Rasterizer::new() {
        Ok(rasterizer) => rasterizer,
        Err(error) => {
            eprintln!("FAIL: rasterizer init: {error:?}");
            std::process::exit(2);
        },
    };

    // Registration succeeds and hands out a key.
    let key = rasterizer.register_memory_font(crossfont::directwrite::MemoryFontRegistration {
        family: String::from(FAMILY),
        slant: Slant::Normal,
        weight: Weight::Normal,
        data: Arc::new(data),
    });
    println!("registered font key: {key:?}");

    let size = Size::new(14.);

    // 1. Family match: registration shadows the system collection.
    let desc = FontDesc::new(FAMILY, Style::Description { slant: Slant::Normal, weight: Weight::Normal });
    match rasterizer.load_font(&desc, size) {
        Ok(loaded) if loaded == key => println!("PASS: load_font matched the registration ({loaded:?})"),
        Ok(loaded) => {
            println!("FAIL: load_font returned a different key {loaded:?} != {key:?}");
            failures += 1;
        },
        Err(error) => {
            println!("FAIL: load_font errored: {error:?}");
            failures += 1;
        },
    }

    // 2. Metrics come from the memory face.
    match rasterizer.metrics(key, size) {
        Ok(metrics) => println!("PASS: metrics advance={} line_height={}", metrics.average_advance, metrics.line_height),
        Err(error) => {
            println!("FAIL: metrics errored: {error:?}");
            failures += 1;
        },
    }

    // 3. Glyph rasterization through the memory face.
    let glyph = rasterizer.get_glyph(crossfont::GlyphKey {
        character: 'A',
        font_key: key,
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

    // 4. Weight mismatch does not shadow-match into the registration (and the
    //    family is not installed system-wide either), so this must fail.
    let bold = FontDesc::new(FAMILY, Style::Description { slant: Slant::Normal, weight: Weight::Bold });
    match rasterizer.load_font(&bold, size) {
        Err(crossfont::Error::FontNotFound(desc)) => {
            println!("PASS: weight mismatch fell through ({desc})");
        },
        Ok(key) => {
            println!("FAIL: bold request matched the normal-weight registration ({key:?})");
            failures += 1;
        },
        Err(error) => {
            println!("FAIL: unexpected error for weight mismatch: {error:?}");
            failures += 1;
        },
    }

    // 5. A completely unknown family still reports FontNotFound.
    let unknown = FontDesc::new("No Such Family Installed Anywhere", Style::Description { slant: Slant::Normal, weight: Weight::Normal });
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

    if failures == 0 {
        println!("MEMORY-FONT-PROBE PASS");
    } else {
        println!("MEMORY-FONT-PROBE FAIL: {failures} failure(s)");
        std::process::exit(1);
    }
}
