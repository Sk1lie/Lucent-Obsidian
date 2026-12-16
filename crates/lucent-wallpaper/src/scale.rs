//! Aspect-ratio scaling helpers shared by the WMF video backend and the wgpu image backend.

use windows::Win32::Foundation::RECT;
use windows::Win32::Media::MediaFoundation::MFVideoNormalizedRect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitMode {
    Cover,
    Contain,
    Stretch,
}

impl FitMode {
    pub fn parse(s: &str) -> Self {
        match s {
            "contain" => Self::Contain,
            "stretch" => Self::Stretch,
            _ => Self::Cover,
        }
    }
}

/// Computes `(scale_x, scale_y, offset_x, offset_y)` mapping output UV `0..1` into source image UV `0..1`.
pub fn image_uv_xform(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32, fit: FitMode) -> [f32; 4] {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || fit == FitMode::Stretch {
        return [1.0, 1.0, 0.0, 0.0];
    }
    let src_aspect = src_w as f32 / src_h as f32;
    let dst_aspect = dst_w as f32 / dst_h as f32;
    let ratio = dst_aspect / src_aspect;

    match fit {
        FitMode::Cover => {
            if ratio > 1.0 {
                // Target is wider than source -> crop top/bottom of source.
                let sy = 1.0 / ratio;
                [1.0, sy, 0.0, (1.0 - sy) * 0.5]
            } else {
                // Target is taller than source -> crop left/right of source.
                let sx = ratio;
                [sx, 1.0, (1.0 - sx) * 0.5, 0.0]
            }
        }
        FitMode::Contain => {
            if ratio > 1.0 {
                // Target is wider -> pillarbox left/right (UV expands beyond 0..1 on X).
                let sx = ratio;
                [sx, 1.0, (1.0 - sx) * 0.5, 0.0]
            } else {
                // Target is taller -> letterbox top/bottom.
                let sy = 1.0 / ratio;
                [1.0, sy, 0.0, (1.0 - sy) * 0.5]
            }
        }
        FitMode::Stretch => [1.0, 1.0, 0.0, 0.0],
    }
}

/// Computes `(src_normalized_rect, dst_pixel_rect)` for `IMFMediaEngine::TransferVideoFrame`.
pub fn video_transfer_rects(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    fit: FitMode,
) -> (MFVideoNormalizedRect, RECT) {
    let full_src = MFVideoNormalizedRect { left: 0.0, top: 0.0, right: 1.0, bottom: 1.0 };
    let full_dst = RECT { left: 0, top: 0, right: dst_w as i32, bottom: dst_h as i32 };
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || fit == FitMode::Stretch {
        return (full_src, full_dst);
    }

    let src_aspect = src_w as f32 / src_h as f32;
    let dst_aspect = dst_w as f32 / dst_h as f32;
    let ratio = dst_aspect / src_aspect;

    match fit {
        FitMode::Cover => {
            if ratio > 1.0 {
                // Crop source vertically.
                let visible_h = (1.0 / ratio).clamp(0.01, 1.0);
                let margin = (1.0 - visible_h) * 0.5;
                (
                    MFVideoNormalizedRect { left: 0.0, top: margin, right: 1.0, bottom: 1.0 - margin },
                    full_dst,
                )
            } else {
                // Crop source horizontally.
                let visible_w = ratio.clamp(0.01, 1.0);
                let margin = (1.0 - visible_w) * 0.5;
                (
                    MFVideoNormalizedRect { left: margin, top: 0.0, right: 1.0 - margin, bottom: 1.0 },
                    full_dst,
                )
            }
        }
        FitMode::Contain => {
            if ratio > 1.0 {
                let w = ((dst_h as f32) * src_aspect).round() as i32;
                let x = ((dst_w as i32) - w) / 2;
                (full_src, RECT { left: x, top: 0, right: x + w, bottom: dst_h as i32 })
            } else {
                let h = ((dst_w as f32) / src_aspect).round() as i32;
                let y = ((dst_h as i32) - h) / 2;
                (full_src, RECT { left: 0, top: y, right: dst_w as i32, bottom: y + h })
            }
        }
        FitMode::Stretch => (full_src, full_dst),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_crops_16x9_into_ultrawide_vertically() {
        let (src, dst) = video_transfer_rects(1920, 1080, 3440, 1440, FitMode::Cover);
        assert_eq!(dst, RECT { left: 0, top: 0, right: 3440, bottom: 1440 });
        assert_eq!(src.left, 0.0);
        assert_eq!(src.right, 1.0);
        assert!(src.top > 0.1 && src.bottom < 0.9);
    }

    #[test]
    fn contain_pillarboxes_16x9_into_ultrawide() {
        let (src, dst) = video_transfer_rects(1920, 1080, 3440, 1440, FitMode::Contain);
        assert_eq!(src.left, 0.0);
        assert_eq!(src.right, 1.0);
        assert!(dst.left > 0 && dst.right < 3440);
        assert_eq!(dst.top, 0);
        assert_eq!(dst.bottom, 1440);
    }

    #[test]
    fn image_uv_stretch_is_identity() {
        assert_eq!(image_uv_xform(1920, 1080, 1080, 1920, FitMode::Stretch), [1.0, 1.0, 0.0, 0.0]);
    }
}
