use {
    super::{
        Canonicalize, CargoWatches,
        bitmap::{BitmapAsset, BitmapSwizzle},
    },
    crate::{
        bitmap::{Bitmap, BitmapColor, BitmapFormat},
        bitmap_font::BitmapFont,
    },
    anyhow::{Context, bail},
    bmfont::{BMFont, OrdinateOrientation},
    serde::Deserialize,
    std::{
        fs::read_to_string,
        io::Cursor,
        path::{Path, PathBuf},
    },
};

/// Holds a description of any generic file.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq)]
pub struct BlobAsset {
    /// The file source.
    src: Option<PathBuf>,
}

super::identity::recipe_fields!(BlobAsset { src });

impl BlobAsset {
    pub fn new(src: impl AsRef<Path>) -> Self {
        let src = src.as_ref().to_path_buf();

        Self { src: Some(src) }
    }

    pub(super) fn bake(&self, cargo_watches: CargoWatches) -> anyhow::Result<Vec<u8>> {
        let src = self.src().context("unspecified blob source")?;
        cargo_watches.re_run_if_changed(src);
        std::fs::read(src).with_context(|| format!("reading blob {}", src.display()))
    }

    pub(super) fn bake_bitmap_font(
        &self,
        cargo_watches: CargoWatches,
    ) -> anyhow::Result<BitmapFont> {
        let src = self.src().context("unspecified bitmap font source")?;
        cargo_watches.re_run_if_changed(src);
        let Some(def_parent) = src.parent() else {
            bail!("bitmap font source has no parent directory")
        };
        let def_file = read_to_string(src).context("Unable to read bitmap font definition file")?;
        let def = BMFont::new(Cursor::new(&def_file), OrdinateOrientation::TopToBottom)
            .context("Unable to parse bitmap font")?;
        let mut pages = Vec::new();
        for page in def.pages() {
            let path = def_parent.join(page);
            let (_, width, pixels) = BitmapAsset::read_pixels_with_watches(
                path,
                Some(BitmapSwizzle::RGBA),
                None,
                cargo_watches,
            )
            .context("Unable to read bitmap font page")?;

            // TODO: Handle format correctly!
            let mut better_pixels = Vec::with_capacity(pixels.len());
            for y in 0..pixels.len() / 4 / width as usize {
                for x in 0..width as usize {
                    let g = pixels[y * width as usize * 4 + x * 4 + 1];
                    let r = pixels[y * width as usize * 4 + x * 4 + 3];
                    if 0xff == r {
                        better_pixels.push(0xff);
                        better_pixels.push(0x00);
                    } else if 0xff == g {
                        better_pixels.push(0x00);
                        better_pixels.push(0xff);
                    } else {
                        better_pixels.push(0x00);
                        better_pixels.push(0x00);
                    }
                    better_pixels.push(0x00);
                }
            }

            pages.push((width, better_pixels));
        }

        // Panic if any page is a different size (the format says they should all be the same)
        let mut page_size = None;
        for (page_width, page_pixels) in &pages {
            let page_height = page_pixels.len() as u32 / 3 / page_width;
            if page_size.is_none() {
                page_size = Some((*page_width, page_height));
            } else if let Some((width, height)) = page_size
                && (*page_width != width || page_height != height)
            {
                bail!("Unexpected bitmap font page size");
            }
        }

        let (width, _) = page_size.ok_or_else(|| anyhow::Error::msg("bitmap font has no pages"))?;

        let page_bufs = pages
            .into_iter()
            .map(|(_, pixels)| {
                Bitmap::new(BitmapColor::Linear, BitmapFormat::Rgb, width, 1, pixels)
            })
            .collect();

        Ok(BitmapFont::new(def_file, page_bufs))
    }

    /// Sets the blob file source.
    pub fn set_src(&mut self, src: impl AsRef<Path>) {
        self.src = Some(src.as_ref().to_path_buf());
    }

    pub fn src(&self) -> Option<&Path> {
        self.src.as_deref()
    }
}

impl Canonicalize for BlobAsset {
    fn canonicalize(&mut self, project_dir: impl AsRef<Path>, src_dir: impl AsRef<Path>) {
        if let Some(src) = self.src() {
            self.src = Some(Self::canonicalize_project_path(project_dir, src_dir, src));
        }
    }
}
