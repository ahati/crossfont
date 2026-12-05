//! Rasterization powered by DirectWrite.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dwrote::{
    FontCollection, FontFace, FontFallback, FontStretch, FontStyle, FontWeight, GlyphOffset,
    GlyphRunAnalysis, TextAnalysisSource, TextAnalysisSourceMethods, DWRITE_GLYPH_RUN,
};

use winapi::shared::ntdef::{HRESULT, LOCALE_NAME_MAX_LENGTH};
use winapi::um::dwrite;
use winapi::um::winnls::GetUserDefaultLocaleName;

use super::{
    BitmapBuffer, Error, FontDesc, FontKey, GlyphKey, Metrics, RasterizedGlyph, Size, Slant, Style,
    Weight,
};

/// DirectWrite uses 0 for missing glyph symbols.
/// https://docs.microsoft.com/en-us/typography/opentype/spec/recom#glyph-0-the-notdef-glyph
const MISSING_GLYPH_INDEX: u16 = 0;

/// Cached DirectWrite font.
struct Font {
    face: FontFace,
    family_name: String,
    weight: FontWeight,
    style: FontStyle,
    stretch: FontStretch,
    /// The index of the placeholder glyph (usually a space).
    placeholder_glyph_index: u16,
    /// The path of the font file, used for loading the font in other libraries.
    path: PathBuf,
}

pub struct DirectWriteRasterizer {
    fonts: HashMap<FontKey, Font>,
    keys: HashMap<FontDesc, FontKey>,
    available_fonts: FontCollection,
    fallback_sequence: Option<FontFallback>,
    /// Fonts registered from memory through [`Self::register_memory_font`];
    /// they shadow the system collection during family matching.
    memory_fonts: Vec<RegisteredMemoryFont>,
    /// The registered memory font consulted as a fallback overlay: it serves
    /// codepoints the loaded primary lacks (the Nerd Font symbols) before
    /// the system's fallback fonts are consulted.
    fallback_overlay: Option<FontKey>,
}

/// See [`DirectWriteRasterizer::register_memory_font`].
pub struct MemoryFontRegistration {
    /// Family name the font is resolved by.
    pub family: String,

    /// Slant of the registered face.
    pub slant: Slant,

    /// Weight of the registered face.
    pub weight: Weight,

    /// The font file's contents; shared with the loaded face.
    pub data: Arc<dyn AsRef<[u8]> + Send + Sync>,
}

impl fmt::Debug for MemoryFontRegistration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryFontRegistration")
            .field("family", &self.family)
            .field("slant", &self.slant)
            .field("weight", &self.weight)
            .field("data", &self.data.as_ref().as_ref().len())
            .finish()
    }
}

/// A [`MemoryFontRegistration`] assigned its [`FontKey`].
struct RegisteredMemoryFont {
    font_key: FontKey,
    /// The family as registered, for the loaded font's fallback lookups.
    family: String,
    /// The lowercased family, for matching `FontDesc` names.
    match_family: String,
    slant: Slant,
    weight: Weight,
    data: Arc<dyn AsRef<[u8]> + Send + Sync>,
}

impl DirectWriteRasterizer {
    fn rasterize_glyph(
        &self,
        face: &FontFace,
        size: Size,
        character: char,
        glyph_index: u16,
    ) -> Result<RasterizedGlyph, Error> {
        let em_size = size.as_px();

        let glyph_run = DWRITE_GLYPH_RUN {
            fontFace: unsafe { face.as_ptr() },
            fontEmSize: em_size,
            glyphCount: 1,
            glyphIndices: &glyph_index,
            glyphAdvances: &0.0,
            glyphOffsets: &GlyphOffset::default(),
            isSideways: 0,
            bidiLevel: 0,
        };

        let rendering_mode = face.get_recommended_rendering_mode_default_params(
            em_size,
            1.,
            dwrote::DWRITE_MEASURING_MODE_NATURAL,
        );

        let glyph_analysis = GlyphRunAnalysis::create(
            &glyph_run,
            1.,
            None,
            rendering_mode,
            dwrote::DWRITE_MEASURING_MODE_NATURAL,
            0.0,
            0.0,
        )?;

        let bounds =
            glyph_analysis.get_alpha_texture_bounds(dwrote::DWRITE_TEXTURE_CLEARTYPE_3x1)?;

        let buffer = BitmapBuffer::Rgb(
            glyph_analysis.create_alpha_texture(dwrote::DWRITE_TEXTURE_CLEARTYPE_3x1, bounds)?,
        );

        Ok(RasterizedGlyph {
            character,
            width: bounds.right - bounds.left,
            height: bounds.bottom - bounds.top,
            top: -bounds.top,
            left: bounds.left,
            advance: (0, 0),
            buffer,
        })
    }

    fn get_loaded_font(&self, font_key: FontKey) -> Result<&Font, Error> {
        self.fonts.get(&font_key).ok_or(Error::UnknownFontKey)
    }

    fn get_glyph_index(&self, face: &FontFace, character: char) -> u16 {
        face.get_glyph_indices(&[character as u32]).first().copied().unwrap_or(MISSING_GLYPH_INDEX)
    }

    /// Register a font from its in-memory file contents.
    ///
    /// The registration shadows every system font of the same family name,
    /// provided the requested slant and weight match exactly, mirroring the
    /// FreeType backend. The DirectWrite face is not built here: that happens
    /// on the first [`Self::load_font`] that resolves to the registration,
    /// through [`Self::load_memory_font`].
    pub fn register_memory_font(&mut self, font: MemoryFontRegistration) -> FontKey {
        let font_key = FontKey::next();
        self.memory_fonts.push(RegisteredMemoryFont {
            font_key,
            family: font.family.clone(),
            match_family: font.family.to_lowercase(),
            slant: font.slant,
            weight: font.weight,
            data: font.data,
        });
        font_key
    }

    /// Designate a registered memory font as the fallback overlay.
    ///
    /// Codepoints the loaded primary font lacks are resolved against this
    /// font before the system's fallback fonts, so Nerd Font symbols render
    /// next to any text font. Passing a key that was not handed out by
    /// [`Self::register_memory_font`] is ignored.
    pub fn set_fallback_overlay(&mut self, font_key: FontKey) {
        if self.memory_fonts.iter().any(|font| font.font_key == font_key) {
            self.fallback_overlay = Some(font_key);
        }
    }

    /// The [`FontKey`] of a memory-registered font matching `desc`, if any.
    fn memory_font_key(&self, desc: &FontDesc) -> Option<FontKey> {
        let Style::Description { slant, weight } = desc.style else { return None };

        self.memory_fonts
            .iter()
            .find(|font| {
                font.match_family == desc.name.to_lowercase()
                    && font.slant == slant
                    && font.weight == weight
            })
            .map(|font| font.font_key)
    }

    /// Build the [`Font`] of a memory-registered font.
    ///
    /// The face is created from the registered bytes through DirectWrite's
    /// custom font file reference, so nothing touches the disk. Since the
    /// family is unlikely to be installed system-wide, glyph fallbacks still
    /// resolve through the system collection.
    fn load_memory_font(&mut self, desc: &FontDesc, font_key: FontKey) -> Result<(), Error> {
        let registered = self
            .memory_fonts
            .iter()
            .find(|font| font.font_key == font_key)
            .expect("memory font key without registration");

        let font_file = dwrote::FontFile::new_from_buffer(registered.data.clone())
            .ok_or_else(|| Error::FontNotFound(desc.clone()))?;
        let face = font_file
            .create_face(0, dwrite::DWRITE_FONT_SIMULATIONS_NONE)
            .map_err(|_| Error::FontNotFound(desc.clone()))?;

        let placeholder_glyph_index = face
            .get_glyph_indices(&[' ' as u32])
            .first()
            .copied()
            .unwrap_or(MISSING_GLYPH_INDEX);

        let font = Font {
            face,
            family_name: registered.family.clone(),
            weight: registered.weight.into(),
            style: registered.slant.into(),
            stretch: FontStretch::Normal,
            placeholder_glyph_index,
            // A memory font has no file for other libraries to load.
            path: PathBuf::new(),
        };

        self.fonts.insert(font_key, font);
        Ok(())
    }

    /// The user's default font family, as chosen in the system configuration.
    ///
    /// Windows stores the console font the user picked through the console
    /// properties dialog in `HKCU\Console` (`FaceName`). When that is absent
    /// or empty, the DirectWrite font fallback resolves the system's default
    /// for the user's locale instead.
    pub fn system_default_family(&self) -> Option<String> {
        use winapi::um::winreg::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

        let subkey: Vec<u16> = "Console".encode_utf16().chain(Some(0)).collect();
        let value: Vec<u16> = "FaceName".encode_utf16().chain(Some(0)).collect();
        let mut buf = [0u16; 128];
        let mut size = (buf.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if status == 0 {
            let len = (size as usize / 2).saturating_sub(1);
            let name = String::from_utf16_lossy(&buf[..len]);
            if !name.is_empty() && name != "(None)" {
                return Some(name);
            }
        }

        // No user choice recorded: DirectWrite's system fallback resolves
        // the default for the user's locale.
        let fallback = self.fallback_sequence.as_ref()?;
        let utf16 = [' ' as u16];
        let locale = get_current_locale();
        let text_analysis_source_data = TextAnalysisSourceData { locale: &locale, length: 1 };
        let text_analysis_source = TextAnalysisSource::from_text(
            Box::new(text_analysis_source_data),
            Cow::Borrowed(&utf16[..]),
        );
        let mapped = fallback.map_characters(
            &text_analysis_source,
            0,
            1,
            &self.available_fonts,
            None,
            FontWeight::Regular,
            FontStyle::from(Slant::Normal),
            FontStretch::Normal,
        );
        mapped.mapped_font.map(|font| font.family_name())
    }

    fn get_fallback_font(&self, loaded_font: &Font, character: char) -> Option<dwrote::Font> {
        let fallback = self.fallback_sequence.as_ref()?;

        let mut buffer = [0u16; 2];
        character.encode_utf16(&mut buffer);

        let length = character.len_utf16() as u32;
        let utf16_codepoints = &buffer[..length as usize];

        let locale = get_current_locale();

        let text_analysis_source_data = TextAnalysisSourceData { locale: &locale, length };
        let text_analysis_source = TextAnalysisSource::from_text(
            Box::new(text_analysis_source_data),
            Cow::Borrowed(utf16_codepoints),
        );

        let fallback_result = fallback.map_characters(
            &text_analysis_source,
            0,
            length,
            &self.available_fonts,
            Some(&loaded_font.family_name),
            loaded_font.weight,
            loaded_font.style,
            loaded_font.stretch,
        );

        fallback_result.mapped_font
    }
}

impl crate::Rasterize for DirectWriteRasterizer {
    fn new() -> Result<DirectWriteRasterizer, Error> {
        Ok(DirectWriteRasterizer {
            fonts: HashMap::new(),
            keys: HashMap::new(),
            available_fonts: FontCollection::system(),
            fallback_sequence: FontFallback::get_system_fallback(),
            memory_fonts: Vec::new(),
            fallback_overlay: None,
        })
    }

    fn metrics(&self, key: FontKey, size: Size) -> Result<Metrics, Error> {
        let face = &self.get_loaded_font(key)?.face;
        let vmetrics = face.metrics().metrics0();

        let scale = size.as_px() / f32::from(vmetrics.designUnitsPerEm);

        let underline_position = f32::from(vmetrics.underlinePosition) * scale;
        let underline_thickness = f32::from(vmetrics.underlineThickness) * scale;

        let strikeout_position = f32::from(vmetrics.strikethroughPosition) * scale;
        let strikeout_thickness = f32::from(vmetrics.strikethroughThickness) * scale;

        let ascent = f32::from(vmetrics.ascent) * scale;
        let descent = -f32::from(vmetrics.descent) * scale;
        let line_gap = f32::from(vmetrics.lineGap) * scale;

        let line_height = f64::from(ascent - descent + line_gap);

        // Since all monospace characters have the same width, we use `!` for horizontal metrics.
        let character = '!';
        let glyph_index = self.get_glyph_index(face, character);

        let glyph_metrics = face.get_design_glyph_metrics(&[glyph_index], false);
        let hmetrics = glyph_metrics.first().ok_or(Error::MetricsNotFound)?;

        let average_advance = f64::from(hmetrics.advanceWidth) * f64::from(scale);

        Ok(Metrics {
            descent,
            average_advance,
            line_height,
            underline_position,
            underline_thickness,
            strikeout_position,
            strikeout_thickness,
        })
    }

    fn load_font(&mut self, desc: &FontDesc, _size: Size) -> Result<FontKey, Error> {
        // Fast path if face is already loaded.
        if let Some(key) = self.keys.get(desc) {
            return Ok(*key);
        }

        // A memory-registered font shadows the system collection, mirroring
        // the FreeType backend: the embedded default font must win over any
        // installed family of the same name.
        if let Some(font_key) = self.memory_font_key(desc) {
            self.load_memory_font(desc, font_key)?;
            return Ok(font_key);
        }

        let family = self
            .available_fonts
            .get_font_family_by_name(&desc.name)
            .ok_or_else(|| Error::FontNotFound(desc.clone()))?;

        let font = match desc.style {
            Style::Description { weight, slant } => {
                // This searches for the "best" font - should mean we don't have to worry about
                // fallbacks if our exact desired weight/style isn't available.
                Ok(family.get_first_matching_font(weight.into(), FontStretch::Normal, slant.into()))
            },
            Style::Specific(ref style) => {
                let mut idx = 0;
                let count = family.get_font_count();

                loop {
                    if idx == count {
                        break Err(Error::FontNotFound(desc.clone()));
                    }

                    let font = family.get_font(idx);

                    if font.face_name() == *style {
                        break Ok(font);
                    }

                    idx += 1;
                }
            },
        }?;

        let key = FontKey::next();
        self.keys.insert(desc.clone(), key);
        self.fonts.insert(key, font.into());

        Ok(key)
    }

    fn get_glyph(&mut self, glyph: GlyphKey) -> Result<RasterizedGlyph, Error> {
        // Materialize the designated overlay face once, before borrowing the
        // font map, so the insert cannot conflict with the reads below.
        if let Some(overlay_key) = self.fallback_overlay {
            if !self.fonts.contains_key(&overlay_key) {
                if let Some(registered) =
                    self.memory_fonts.iter().find(|font| font.font_key == overlay_key)
                {
                    if let Some(font_file) = dwrote::FontFile::new_from_buffer(registered.data.clone())
                    {
                        if let Ok(face) =
                            font_file.create_face(0, dwrite::DWRITE_FONT_SIMULATIONS_NONE)
                        {
                            let placeholder_glyph_index = face
                                .get_glyph_indices(&[' ' as u32])
                                .first()
                                .copied()
                                .unwrap_or(MISSING_GLYPH_INDEX);
                            let font = Font {
                                face,
                                family_name: registered.family.clone(),
                                weight: registered.weight.into(),
                                style: registered.slant.into(),
                                stretch: FontStretch::Normal,
                                placeholder_glyph_index,
                                // A memory font has no file for other
                                // libraries to load.
                                path: PathBuf::new(),
                            };
                            self.fonts.insert(overlay_key, font);
                        }
                    }
                }
            }
        }

        let loaded_font = self.get_loaded_font(glyph.font_key)?;

        let loaded_fallback_font;
        let mut font = loaded_font;
        let mut glyph_index = self.get_glyph_index(&loaded_font.face, glyph.character);
        if glyph_index == MISSING_GLYPH_INDEX {
            // The fallback overlay (registered symbols font) is consulted
            // before the system's fallback fonts: it covers only PUA/symbol
            // codepoints and cannot shadow text rendering. Both borrows of
            // `self.fonts` below are immutable, so they coexist.
            if let Some(overlay_key) = self.fallback_overlay.filter(|key| *key != glyph.font_key)
            {
                if let Some(overlay) = self.fonts.get(&overlay_key) {
                    let overlay_index =
                        self.get_glyph_index(&overlay.face, glyph.character);
                    if overlay_index != MISSING_GLYPH_INDEX {
                        glyph_index = overlay_index;
                        font = overlay;
                    }
                }
            }
        }
        if glyph_index == MISSING_GLYPH_INDEX {
            if let Some(fallback_font) = self.get_fallback_font(loaded_font, glyph.character) {
                loaded_fallback_font = Font::from(fallback_font);
                glyph_index = self.get_glyph_index(&loaded_fallback_font.face, glyph.character);
                font = &loaded_fallback_font;
            }
        }

        let rasterized_glyph =
            self.rasterize_glyph(&font.face, glyph.size, glyph.character, glyph_index)?;

        if glyph_index == MISSING_GLYPH_INDEX {
            Err(Error::MissingGlyph(rasterized_glyph))
        } else {
            Ok(rasterized_glyph)
        }
    }

    fn kerning(&mut self, _left: GlyphKey, _right: GlyphKey) -> (f32, f32) {
        (0., 0.)
    }

    fn get_glyph_by_index(
        &mut self,
        font_key: FontKey,
        size: Size,
        glyph_index: u32,
    ) -> Result<RasterizedGlyph, Error> {
        let font = self.get_loaded_font(font_key)?;

        // Index `0` is the `.notdef` glyph; render the placeholder instead.
        let index = if glyph_index == u32::from(MISSING_GLYPH_INDEX) {
            font.placeholder_glyph_index
        } else {
            glyph_index as u16
        };

        // Fallbacks are not consulted, since shaped glyphs belong to a
        // specific font.
        self.rasterize_glyph(&font.face, size, ' ', index)
    }

    fn font_path(&self, key: FontKey) -> Result<(&Path, u32), Error> {
        Ok((&self.get_loaded_font(key)?.path, 0))
    }
}

impl From<dwrote::Font> for Font {
    fn from(font: dwrote::Font) -> Font {
        let face = font.create_font_face();
        let placeholder_glyph_index =
            face.get_glyph_indices(&[' ' as u32]).first().copied().unwrap_or(MISSING_GLYPH_INDEX);

        // Locate the file backing the font face, to allow loading the font in other libraries.
        let path = face
            .get_files()
            .first()
            .and_then(dwrote::FontFile::get_font_file_path)
            .map(PathBuf::from)
            .unwrap_or_default();

        Font {
            face,
            family_name: font.family_name(),
            weight: font.weight(),
            style: font.style(),
            stretch: font.stretch(),
            placeholder_glyph_index,
            path,
        }
    }
}

impl From<Weight> for FontWeight {
    fn from(weight: Weight) -> FontWeight {
        match weight {
            Weight::Bold => FontWeight::Bold,
            Weight::Normal => FontWeight::Regular,
        }
    }
}

impl From<Slant> for FontStyle {
    fn from(slant: Slant) -> FontStyle {
        match slant {
            Slant::Oblique => FontStyle::Oblique,
            Slant::Italic => FontStyle::Italic,
            Slant::Normal => FontStyle::Normal,
        }
    }
}

fn get_current_locale() -> String {
    let mut buffer = vec![0u16; LOCALE_NAME_MAX_LENGTH];
    let len =
        unsafe { GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32) as usize };

    // `len` includes null byte, which we don't need in Rust.
    OsString::from_wide(&buffer[..len - 1]).into_string().expect("Locale not valid unicode")
}

/// Font fallback information for dwrote's TextAnalysisSource.
struct TextAnalysisSourceData<'a> {
    locale: &'a str,
    length: u32,
}

impl TextAnalysisSourceMethods for TextAnalysisSourceData<'_> {
    fn get_locale_name(&self, _text_position: u32) -> (Cow<str>, u32) {
        (Cow::Borrowed(self.locale), self.length)
    }

    fn get_paragraph_reading_direction(&self) -> dwrite::DWRITE_READING_DIRECTION {
        dwrite::DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
    }
}

impl From<HRESULT> for Error {
    fn from(hresult: HRESULT) -> Self {
        let message = format!("a DirectWrite rendering error occurred: {:X}", hresult);
        Error::PlatformError(message)
    }
}
