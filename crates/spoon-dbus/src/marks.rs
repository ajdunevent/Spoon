//! What tells the user's accounts apart: a color and an icon each.

/// GNOME's accent colors, which are offered.
pub const COLORS: [&str; 9] = [
    "#3584e4", "#3a944a", "#ed5b00", "#9141ac", "#c88800", "#2190a4", "#d56199", "#e62d42",
    "#6f8396",
];

/// The icons, called `account-….-symbolic`.
pub const ICONS: [&str; 25] = [
    "leaf",
    "briefcase",
    "people",
    "globe",
    "heart",
    "coffee",
    "cat",
    "dog",
    "gamepad",
    "music-note",
    "open-book",
    "car",
    "building",
    "graduation-cap",
    "mountain",
    "paintbrush",
    "photo-camera",
    "laptop",
    "wrench",
    "bicycle",
    "football",
    "puzzle-piece",
    "fish",
    "cake",
    "airplane",
];

/// Red, green and blue of a color like `#3584e4`.
pub fn parts(color: &str) -> Option<[u8; 3]> {
    let hex = color.strip_prefix('#').filter(|h| h.len() == 6)?;
    let part = |at: usize| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok();
    Some([part(0)?, part(2)?, part(4)?])
}

/// As it looks to people: how light it is, and two for its hue (Oklab).
fn seen(color: &str) -> Option<[f64; 3]> {
    let [r, g, b] = parts(color)?.map(|part| {
        let part = f64::from(part) / 255.0;
        match part <= 0.04045 {
            true => part / 12.92,
            false => ((part + 0.055) / 1.055).powf(2.4),
        }
    });
    let l = (0.412_221_5 * r + 0.536_332_5 * g + 0.051_446 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_9 * b).cbrt();
    let s = (0.088_302_5 * r + 0.281_718_8 * g + 0.629_978_7 * b).cbrt();
    Some([
        0.210_454_3 * l + 0.793_617_8 * m - 0.004_072 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904 * l + 0.782_771_8 * m - 0.808_675_8 * s,
    ])
}

/// Whether two colors are too much the same to tell accounts apart.
pub fn alike(one: &str, other: &str) -> bool {
    let (Some(one), Some(other)) = (seen(one), seen(other)) else {
        return one == other;
    };
    let parts = one.iter().zip(other);
    let far: f64 = parts.map(|(a, b)| (a - b).powi(2)).sum();
    far.sqrt() < 0.07
}

/// Whether white is easier to see on it than black.
pub fn is_dark(color: &str) -> bool {
    seen(color).is_none_or(|[light, ..]| light < 0.72)
}

/// The first of the colors, or else any other, that isn't like one of these.
pub fn free_color(used: &[&str]) -> String {
    let free = |color: &str| !used.iter().any(|u| alike(u, color));
    if let Some(color) = COLORS.into_iter().find(|c| free(c)) {
        return color.to_owned();
    }
    const STEPS: [u8; 5] = [0x30, 0x60, 0x90, 0xc0, 0xf0];
    let all = STEPS.into_iter().flat_map(|r| {
        let two = STEPS.into_iter().flat_map(move |g| STEPS.map(|b| (g, b)));
        two.map(move |(g, b)| format!("#{r:02x}{g:02x}{b:02x}"))
    });
    all.into_iter()
        .find(|c| free(c))
        .unwrap_or_else(|| COLORS[0].to_owned())
}

/// The first icon that isn't one of these, or the first of all.
pub fn free_icon(used: &[&str]) -> String {
    let free = ICONS.into_iter().find(|i| !used.contains(i));
    free.unwrap_or(ICONS[0]).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_are_apart() {
        for (i, one) in COLORS.iter().enumerate() {
            assert!(
                COLORS[i + 1..].iter().all(|other| !alike(one, other)),
                "{one}"
            );
            assert!(is_dark(one), "{one}");
        }
        assert!(alike("#3584e4", "#3a86e2") && !is_dark("#f9e79f"));
        assert_eq!(parts("#0102ff"), Some([1, 2, 255]));
        assert_eq!(parts("red"), None);
        assert_eq!(parts("#ééé"), None);
    }

    #[test]
    fn there_is_always_another() {
        let mut used: Vec<String> = Vec::new();
        for _ in 0..20 {
            let all: Vec<&str> = used.iter().map(String::as_str).collect();
            let next = free_color(&all);
            assert!(!used.iter().any(|u| alike(u, &next)));
            used.push(next);
        }
        assert_eq!(free_icon(&["leaf", "people"]), "briefcase");
    }
}
