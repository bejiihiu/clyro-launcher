//! inline vector icons.
//!
//! everything is a small svg blob drawn with `currentColor`, so the caller
//! only has to set `.text_color(...)`. no asset pipeline needed yet; when the
//! launcher grows real artwork, swap these for an `AssetSource`.

use gpui::{Rgba, rgb};

macro_rules! icon {
    ($name:ident, $svg:expr) => {
        pub const $name: &[u8] = $svg;
    };
}

icon!(
    GRID,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="3.5" width="6.6" height="6.6" rx="1.6"/><rect x="13.9" y="3.5" width="6.6" height="6.6" rx="1.6"/><rect x="3.5" y="13.9" width="6.6" height="6.6" rx="1.6"/><rect x="13.9" y="13.9" width="6.6" height="6.6" rx="1.6"/></svg>"##
);

icon!(
    LIST,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"><path d="M9 6h11M9 12h11M9 18h11"/><circle cx="4.5" cy="6" r="1.1" fill="currentColor" stroke="none"/><circle cx="4.5" cy="12" r="1.1" fill="currentColor" stroke="none"/><circle cx="4.5" cy="18" r="1.1" fill="currentColor" stroke="none"/></svg>"##
);

icon!(
    FORK,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><circle cx="6.5" cy="5" r="2.1"/><circle cx="17.5" cy="5" r="2.1"/><circle cx="12" cy="19" r="2.1"/><path d="M6.5 7.1v2.4a3 3 0 0 0 3 3h5a3 3 0 0 0 3-3V7.1"/><path d="M12 12.5v4.4"/></svg>"##
);

icon!(
    DOWNLOAD,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3.5v10.4"/><path d="m7.8 9.9 4.2 4.2 4.2-4.2"/><path d="M4 17v2.2A1.8 1.8 0 0 0 5.8 21h12.4A1.8 1.8 0 0 0 20 19.2V17"/></svg>"##
);

icon!(
    CUBE,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="m12 2.6 8 4.4v9.9l-8 4.5-8-4.5V7z"/><path d="M12 12 20 7M12 12v9.4M12 12 4 7"/></svg>"##
);

icon!(
    LAYERS,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="m12 3 9 4.6-9 4.6-9-4.6z"/><path d="m3 12.2 9 4.6 9-4.6"/><path d="m3 16.7 9 4.6 9-4.6"/></svg>"##
);

icon!(
    USER,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="8" r="3.6"/><path d="M4.6 20.4a7.5 7.5 0 0 1 14.8 0"/></svg>"##
);

icon!(
    SETTINGS,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3.1"/><path d="M12 2.8v2.4M12 18.8v2.4M2.8 12h2.4M18.8 12h2.4M5.5 5.5l1.7 1.7M16.8 16.8l1.7 1.7M18.5 5.5l-1.7 1.7M7.2 16.8l-1.7 1.7"/></svg>"##
);

icon!(
    SEARCH,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><circle cx="10.8" cy="10.8" r="6.4"/><path d="m15.6 15.6 4.1 4.1"/></svg>"##
);

icon!(
    CHEVRON_DOWN,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="m6.5 9.5 5.5 5.5 5.5-5.5"/></svg>"##
);

icon!(
    CHEVRON_RIGHT,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="m9.5 6.5 5.5 5.5-5.5 5.5"/></svg>"##
);

icon!(
    PLUS,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"><path d="M12 5v14M5 12h14"/></svg>"##
);

icon!(
    X,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><path d="m6 6 12 12M18 6 6 18"/></svg>"##
);

icon!(
    PLAY,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="currentColor"><path d="M8.2 5.1a1 1 0 0 1 1.52-.85l9.2 5.9a1 1 0 0 1 0 1.7l-9.2 5.9a1 1 0 0 1-1.52-.85z"/></svg>"##
);

icon!(
    SYNC,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M20 11.2a8 8 0 0 0-13.7-5L4 8.4"/><path d="M4 4.2v4.2h4.2"/><path d="M4 12.8a8 8 0 0 0 13.7 5l2.3-2.2"/><path d="M20 19.8v-4.2h-4.2"/></svg>"##
);

icon!(
    EDIT,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M4 20h4.2L20 8.2a2.3 2.3 0 0 0 0-3.2l-1-1a2.3 2.3 0 0 0-3.2 0L4 15.8z"/><path d="m14.2 5.4 4.4 4.4"/></svg>"##
);

icon!(
    FOLDER,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 7.4A1.9 1.9 0 0 1 5.4 5.5h3.7l2 2.3h7.5a1.9 1.9 0 0 1 1.9 1.9v7.4a1.9 1.9 0 0 1-1.9 1.9H5.4a1.9 1.9 0 0 1-1.9-1.9z"/></svg>"##
);

icon!(
    EXTERNAL,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M13.5 4.5H20v6.5"/><path d="M20 4.5 11 13.5"/><path d="M18 14.5v4a1.7 1.7 0 0 1-1.7 1.7H5.7A1.7 1.7 0 0 1 4 18.5V7.9a1.7 1.7 0 0 1 1.7-1.7h4"/></svg>"##
);

icon!(
    FILTER,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M4 5.5h16l-6.2 7.3v5.4l-3.6 1.8v-7.2z"/></svg>"##
);

icon!(
    CHECK,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="m5 12.5 4.6 4.6L19 7.5"/></svg>"##
);

icon!(
    INFO,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.4"/><path d="M12 11.2v5"/><circle cx="12" cy="7.9" r="0.7" fill="currentColor" stroke="none"/></svg>"##
);

icon!(
    COPY,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><rect x="8.5" y="8.5" width="11" height="11" rx="2.2"/><path d="M15.5 8.5V6.7a2.2 2.2 0 0 0-2.2-2.2H6.7a2.2 2.2 0 0 0-2.2 2.2v6.6a2.2 2.2 0 0 0 2.2 2.2h1.8"/></svg>"##
);

icon!(
    CLOCK,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.2"/><path d="M12 7.4V12l3.1 1.9"/></svg>"##
);

icon!(
    WARNING,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3.8 21 19.6H3z"/><path d="M12 9.4v4.3"/><circle cx="12" cy="16.9" r="0.6" fill="currentColor" stroke="none"/></svg>"##
);

icon!(
    PAUSE,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="currentColor"><rect x="7" y="5" width="3.6" height="14" rx="1.2"/><rect x="13.4" y="5" width="3.6" height="14" rx="1.2"/></svg>"##
);

icon!(
    TRASH,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M4.5 6.5h15"/><path d="M9.5 6.5V4.8A1.3 1.3 0 0 1 10.8 3.5h2.4a1.3 1.3 0 0 1 1.3 1.3v1.7"/><path d="M6.6 6.5 7.4 19a1.6 1.6 0 0 0 1.6 1.5h6a1.6 1.6 0 0 0 1.6-1.5l.8-12.5"/><path d="M10.4 10v6M13.6 10v6"/></svg>"##
);

icon!(
    MINUS,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"><path d="M5 12h14"/></svg>"##
);

icon!(
    GLOBE,
    br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.4"/><path d="M3.6 12h16.8"/><path d="M12 3.6c2.3 2.4 3.5 5.3 3.5 8.4s-1.2 6-3.5 8.4c-2.3-2.4-3.5-5.3-3.5-8.4s1.2-6 3.5-8.4z"/></svg>"##
);

/// the app mark: a little isometric block, drawn once at the top left.
pub const LOGO: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none"><path d="m12 2.6 8.6 4.7v9.4L12 21.4l-8.6-4.7V7.3z" fill="#8ada90" fill-opacity="0.16" stroke="#8ada90" stroke-width="1.6" stroke-linejoin="round"/><path d="M12 12 20.6 7.3M12 12v9.4M12 12 3.4 7.3" stroke="#8ada90" stroke-width="1.6" stroke-linejoin="round"/><path d="m8 9.6 4-2.2 4 2.2-4 2.2z" fill="#8ada90" fill-opacity="0.5"/></svg>"##;

/// one layer of the generated voxel icon. gpui paints svg assets through a
/// single-colour tint, so a multi-colour block has to be a stack of
/// single-colour svgs instead of one file.
pub struct VoxelLayer {
    pub svg: Vec<u8>,
    pub color: Rgba,
}

/// generate the isometric voxel for an instance, tinted with its accent.
///
/// `variant` shifts the ore speckles so instances that share a colour still
/// read as different blocks.
pub fn voxel_layers(base: u32, variant: u8) -> Vec<VoxelLayer> {
    let top = shade(base, 1.34);
    let left = base;
    let right = shade(base, 0.66);
    let edge = shade(base, 1.62);

    let wrap = |inner: String| -> Vec<u8> {
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="12" height="12" viewBox="0 0 12 12">{inner}</svg>"##
        )
        .into_bytes()
    };

    let rim = wrap(
        r##"<path d="M6 0.3 11.7 3.15v5.7L6 11.7 0.3 8.85v-5.7z" fill="#ffffff" fill-opacity="0.32"/>"##
            .into(),
    );

    let top_face =
        wrap(r##"<polygon points="6,0.35 11.65,3.17 6,6 0.35,3.17" fill="#ffffff"/>"##.into());
    let left_face =
        wrap(r##"<polygon points="0.35,3.17 6,6 6,11.65 0.35,8.82" fill="#ffffff"/>"##.into());
    let right_face =
        wrap(r##"<polygon points="6,6 11.65,3.17 11.65,8.82 6,11.65" fill="#ffffff"/>"##.into());

    let mut detail = String::with_capacity(900);
    detail.push_str(
        r##"<polygon points="6,0.75 11.1,3.2 6,5.6 0.9,3.2" fill="#ffffff" fill-opacity="0.3"/>"##,
    );
    detail.push_str(
        r##"<path d="M6 6v5.6M6 6 11.6 3.2" stroke="#ffffff" stroke-opacity="0.24" stroke-width="0.28" fill="none"/>"##,
    );
    for (x, y) in speckle_points(variant) {
        detail.push_str(&format!(
            r##"<rect x="{x}" y="{y}" width="0.62" height="0.62" fill="#ffffff" fill-opacity="0.38"/>"##
        ));
    }

    vec![
        VoxelLayer {
            svg: rim,
            color: rgb(0x000000),
        },
        VoxelLayer {
            svg: top_face,
            color: rgb(top),
        },
        VoxelLayer {
            svg: left_face,
            color: rgb(left),
        },
        VoxelLayer {
            svg: right_face,
            color: rgb(right),
        },
        VoxelLayer {
            svg: wrap(detail),
            color: rgb(edge),
        },
    ]
}

fn speckle_points(variant: u8) -> [(f32, f32); 5] {
    let n = (variant % 4) as f32;
    [
        (1.6, 4.5 + n * 0.3),
        (2.9, 6.4 - n * 0.2),
        (4.2, 5.4 + n * 0.4),
        (7.4, 6.7 + n * 0.2),
        (9.1, 8.1 - n * 0.3),
    ]
}

fn shade(color: u32, factor: f32) -> u32 {
    let r = ((color >> 16) & 0xff) as f32;
    let g = ((color >> 8) & 0xff) as f32;
    let b = (color & 0xff) as f32;
    let mix = |v: f32| (v * factor).clamp(0.0, 255.0) as u32;
    (mix(r) << 16) | (mix(g) << 8) | mix(b)
}
