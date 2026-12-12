//! CSS colors, and how mail colors made for white paper are shown on the
//! dark reading pane: dark text turns light, light backgrounds turn dark,
//! hue kept. Strong colors (buttons, logos) stay as they are.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// A parsed color value: `transparent` (or alpha 0) is no color at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorValue {
    Color(Color),
    Transparent,
}

impl Color {
    pub const WHITE: Color = Color::rgb(255, 255, 255);

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb()`/`rgba()`, names, `transparent`.
    pub fn parse(value: &str) -> Option<ColorValue> {
        let value = value.trim().to_ascii_lowercase();
        if value == "transparent" {
            return Some(ColorValue::Transparent);
        }
        if let Some(hex) = value.strip_prefix('#') {
            return parse_hex(hex);
        }
        if let Some(arguments) = value
            .strip_prefix("rgba(")
            .or_else(|| value.strip_prefix("rgb("))
            .and_then(|rest| rest.strip_suffix(')'))
        {
            return parse_rgb(arguments);
        }
        // Some mail writes hex colors without the `#` (in `bgcolor`).
        if value.len() == 6 && value.chars().all(|c| c.is_ascii_hexdigit()) {
            return parse_hex(&value);
        }
        named(&value).map(ColorValue::Color)
    }

    /// (hue 0..360, saturation 0..1, lightness 0..1)
    pub fn hsl(self) -> (f32, f32, f32) {
        let [r, g, b] = [self.r, self.g, self.b].map(|c| c as f32 / 255.0);
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let lightness = (max + min) / 2.0;
        let delta = max - min;
        if delta == 0.0 {
            return (0.0, 0.0, lightness);
        }
        let saturation = delta / (1.0 - (2.0 * lightness - 1.0).abs());
        let hue = if max == r {
            60.0 * ((g - b) / delta).rem_euclid(6.0)
        } else if max == g {
            60.0 * ((b - r) / delta + 2.0)
        } else {
            60.0 * ((r - g) / delta + 4.0)
        };
        (hue, saturation.min(1.0), lightness)
    }

    pub fn from_hsl(hue: f32, saturation: f32, lightness: f32) -> Self {
        let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
        let x = chroma * (1.0 - ((hue / 60.0).rem_euclid(2.0) - 1.0).abs());
        let m = lightness - chroma / 2.0;
        let (r, g, b) = match hue.rem_euclid(360.0) {
            h if h < 60.0 => (chroma, x, 0.0),
            h if h < 120.0 => (x, chroma, 0.0),
            h if h < 180.0 => (0.0, chroma, x),
            h if h < 240.0 => (0.0, x, chroma),
            h if h < 300.0 => (x, 0.0, chroma),
            _ => (chroma, 0.0, x),
        };
        let channel = |c: f32| ((c + m) * 255.0).round().clamp(0.0, 255.0) as u8;
        Color::rgb(channel(r), channel(g), channel(b))
    }

    /// Relative luminance (WCAG), 0 for black to 1 for white.
    pub fn luminance(self) -> f32 {
        let linear = |c: u8| {
            let c = c as f32 / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(self.r) + 0.7152 * linear(self.g) + 0.0722 * linear(self.b)
    }

    /// Whether this is (almost) white or a very light gray: the color of the
    /// paper itself, which needs no box of its own.
    pub fn is_paper(self) -> bool {
        let (_, saturation, lightness) = self.hsl();
        lightness > 0.93 || (lightness > 0.85 && saturation < 0.25)
    }

    /// Text color for the dark pane: dark text becomes light, light text and
    /// strong colors stay.
    pub fn for_dark_text(self) -> Color {
        let (hue, saturation, lightness) = self.hsl();
        if self.luminance() >= 0.2 {
            return self;
        }
        Color::from_hsl(hue, saturation.min(0.7), (1.0 - lightness).clamp(0.68, 0.9))
    }

    /// Background color for the dark pane, or `None` for paper (the pane's
    /// own background): light backgrounds become dark tints of their hue.
    pub fn for_dark_background(self) -> Option<Color> {
        if self.is_paper() {
            return None;
        }
        let (hue, saturation, lightness) = self.hsl();
        if lightness > 0.6 {
            return Some(Color::from_hsl(hue, saturation * 0.5, 0.2));
        }
        Some(self)
    }
}

fn parse_hex(hex: &str) -> Option<ColorValue> {
    let digit = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let bytes = hex.as_bytes();
    let pair = |i: usize| Some(digit(bytes[i])? * 16 + digit(bytes[i + 1])?);
    match bytes.len() {
        3 | 4 => {
            let short = |i: usize| digit(bytes[i]).map(|d| d * 17);
            if bytes.len() == 4 && short(3)? == 0 {
                return Some(ColorValue::Transparent);
            }
            Some(ColorValue::Color(Color::rgb(
                short(0)?,
                short(1)?,
                short(2)?,
            )))
        }
        6 | 8 => {
            if bytes.len() == 8 && pair(6)? == 0 {
                return Some(ColorValue::Transparent);
            }
            Some(ColorValue::Color(Color::rgb(pair(0)?, pair(2)?, pair(4)?)))
        }
        _ => None,
    }
}

fn parse_rgb(arguments: &str) -> Option<ColorValue> {
    // Both `rgb(1, 2, 3)` and `rgb(1 2 3 / 50%)`.
    let parts: Vec<&str> = arguments
        .split([',', ' ', '/'])
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() < 3 {
        return None;
    }
    let channel = |part: &str| -> Option<u8> {
        if let Some(percent) = part.strip_suffix('%') {
            let value: f32 = percent.parse().ok()?;
            return Some((value * 2.55).round().clamp(0.0, 255.0) as u8);
        }
        let value: f32 = part.parse().ok()?;
        Some(value.round().clamp(0.0, 255.0) as u8)
    };
    if let Some(alpha) = parts.get(3) {
        let alpha: f32 = match alpha.strip_suffix('%') {
            Some(percent) => percent.parse::<f32>().ok()? / 100.0,
            None => alpha.parse().ok()?,
        };
        if alpha <= 0.0 {
            return Some(ColorValue::Transparent);
        }
    }
    Some(ColorValue::Color(Color::rgb(
        channel(parts[0])?,
        channel(parts[1])?,
        channel(parts[2])?,
    )))
}

fn named(name: &str) -> Option<Color> {
    let rgb = match name {
        "black" => 0x000000,
        "white" => 0xffffff,
        "red" => 0xff0000,
        "green" => 0x008000,
        "blue" => 0x0000ff,
        "yellow" => 0xffff00,
        "orange" => 0xffa500,
        "purple" => 0x800080,
        "gray" | "grey" => 0x808080,
        "silver" => 0xc0c0c0,
        "maroon" => 0x800000,
        "navy" => 0x000080,
        "teal" => 0x008080,
        "olive" => 0x808000,
        "lime" => 0x00ff00,
        "aqua" | "cyan" => 0x00ffff,
        "fuchsia" | "magenta" => 0xff00ff,
        "darkgray" | "darkgrey" => 0xa9a9a9,
        "dimgray" | "dimgrey" => 0x696969,
        "lightgray" | "lightgrey" => 0xd3d3d3,
        "gainsboro" => 0xdcdcdc,
        "whitesmoke" => 0xf5f5f5,
        "darkblue" => 0x00008b,
        "darkred" => 0x8b0000,
        "darkgreen" => 0x006400,
        "steelblue" => 0x4682b4,
        "royalblue" => 0x4169e1,
        "dodgerblue" => 0x1e90ff,
        "crimson" => 0xdc143c,
        "gold" => 0xffd700,
        "beige" => 0xf5f5dc,
        "ivory" => 0xfffff0,
        "linen" => 0xfaf0e6,
        "snow" => 0xfffafa,
        "aliceblue" => 0xf0f8ff,
        "lightyellow" => 0xffffe0,
        "lightblue" => 0xadd8e6,
        "pink" => 0xffc0cb,
        "brown" => 0xa52a2a,
        _ => return None,
    };
    Some(Color::rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn color(value: &str) -> Color {
        match Color::parse(value) {
            Some(ColorValue::Color(color)) => color,
            other => panic!("{value}: {other:?}"),
        }
    }

    #[test]
    fn css_colors_parse() {
        assert_eq!(color("#fff"), Color::WHITE);
        assert_eq!(color("#1A73E8"), Color::rgb(0x1a, 0x73, 0xe8));
        assert_eq!(color("rgb(10, 20, 30)"), Color::rgb(10, 20, 30));
        assert_eq!(color("rgba(10,20,30,0.5)"), Color::rgb(10, 20, 30));
        assert_eq!(color("rgb(100% 0% 0% / 1)"), Color::rgb(255, 0, 0));
        assert_eq!(color("WhiteSmoke"), Color::rgb(0xf5, 0xf5, 0xf5));
        assert_eq!(color("336699"), Color::rgb(0x33, 0x66, 0x99));
        assert_eq!(Color::parse("transparent"), Some(ColorValue::Transparent));
        assert_eq!(Color::parse("rgba(0,0,0,0)"), Some(ColorValue::Transparent));
        assert_eq!(
            Color::parse("#12345678"),
            Some(ColorValue::Color(Color::rgb(0x12, 0x34, 0x56)))
        );
        assert_eq!(Color::parse("#00000000"), Some(ColorValue::Transparent));
        assert_eq!(Color::parse("inherit"), None);
        assert_eq!(Color::parse("#12"), None);
    }

    #[test]
    fn hsl_round_trips() {
        for c in [
            Color::rgb(0x1a, 0x73, 0xe8),
            Color::rgb(200, 30, 40),
            Color::rgb(0, 0, 0),
            Color::rgb(250, 250, 240),
        ] {
            let (h, s, l) = c.hsl();
            let back = Color::from_hsl(h, s, l);
            for (a, b) in [(c.r, back.r), (c.g, back.g), (c.b, back.b)] {
                assert!(a.abs_diff(b) <= 1, "{c:?} -> {back:?}");
            }
        }
    }

    #[test]
    fn colors_adapt_to_the_dark_pane() {
        // Dark text turns light; light text and strong colors stay.
        let text = color("#333333").for_dark_text();
        assert!(text.luminance() > 0.4, "{text:?}");
        assert_eq!(Color::WHITE.for_dark_text(), Color::WHITE);
        // Mid blue links get lighter, keeping their hue.
        let button_blue = color("#1a73e8");
        let link = button_blue.for_dark_text();
        assert!(link.luminance() > 0.3, "{link:?}");
        assert!((link.hsl().0 - button_blue.hsl().0).abs() < 2.0);
        // White and light-gray paper disappear; light tints turn dark;
        // strong backgrounds stay.
        assert_eq!(Color::WHITE.for_dark_background(), None);
        assert_eq!(color("#f4f4f4").for_dark_background(), None);
        let note = color("#fff3cd").for_dark_background().unwrap();
        assert!(note.luminance() < 0.1, "{note:?}");
        assert_eq!(button_blue.for_dark_background(), Some(button_blue));
    }
}
