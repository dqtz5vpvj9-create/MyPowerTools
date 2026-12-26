use std::fmt;

pub const MAX_TIP_LENGTH: usize = 260;
pub const MAX_ENABLED_COUNT: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct Guid {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

impl Guid {
    pub const EMPTY: Self = Self {
        d1: 0,
        d2: 0,
        d3: 0,
        d4: [0; 8],
    };

    pub const fn is_empty(self) -> bool {
        self.d1 == 0
            && self.d2 == 0
            && self.d3 == 0
            && self.d4[0] == 0
            && self.d4[1] == 0
            && self.d4[2] == 0
            && self.d4[3] == 0
            && self.d4[4] == 0
            && self.d4[5] == 0
            && self.d4[6] == 0
            && self.d4[7] == 0
    }

    pub const fn keyboard_layout(klid: u32) -> Self {
        Self {
            d1: klid,
            d2: 0,
            d3: 0,
            d4: [0; 8],
        }
    }

    pub const fn read_keyboard_layout_id(self) -> u32 {
        self.d1
    }

    /// Parses exact braced GUID `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}` (case-insensitive).
    pub fn parse_braced(raw: &str) -> Option<Self> {
        if !raw.is_ascii() {
            return None;
        }
        let bytes = raw.as_bytes();
        if bytes.len() != 38 || bytes[0] != b'{' || bytes[37] != b'}' {
            return None;
        }
        Self::parse_hyphenated(&raw[1..37])
    }

    /// Parses hyphenated GUID `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` (case-insensitive).
    pub fn parse_hyphenated(raw: &str) -> Option<Self> {
        if !raw.is_ascii() {
            return None;
        }
        let b = raw.as_bytes();
        if b.len() != 36 || b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' {
            return None;
        }
        let d1 = parse_hex_u32(&raw[0..8])?;
        let d2 = parse_hex_u16(&raw[9..13])?;
        let d3 = parse_hex_u16(&raw[14..18])?;
        let mut d4 = [0u8; 8];
        d4[0] = parse_hex_u8(&raw[19..21])?;
        d4[1] = parse_hex_u8(&raw[21..23])?;
        d4[2] = parse_hex_u8(&raw[24..26])?;
        d4[3] = parse_hex_u8(&raw[26..28])?;
        d4[4] = parse_hex_u8(&raw[28..30])?;
        d4[5] = parse_hex_u8(&raw[30..32])?;
        d4[6] = parse_hex_u8(&raw[32..34])?;
        d4[7] = parse_hex_u8(&raw[34..36])?;
        Some(Self { d1, d2, d3, d4 })
    }

    /// Parses either braced or hyphenated GUID string (trimmed).
    pub fn parse_flex(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.len() == 38 {
            Self::parse_braced(trimmed)
        } else if trimmed.len() == 36 {
            Self::parse_hyphenated(trimmed)
        } else {
            None
        }
    }

    /// Uppercase braced format matching .NET `Guid.ToString("B").ToUpperInvariant()`.
    pub fn to_braced_upper(self) -> String {
        format!(
            "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
            self.d1,
            self.d2,
            self.d3,
            self.d4[0],
            self.d4[1],
            self.d4[2],
            self.d4[3],
            self.d4[4],
            self.d4[5],
            self.d4[6],
            self.d4[7],
        )
    }

    /// Lowercase hyphenated format matching .NET System.Text.Json `Guid` output.
    pub fn to_hyphenated_lower(self) -> String {
        format!(
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            self.d1,
            self.d2,
            self.d3,
            self.d4[0],
            self.d4[1],
            self.d4[2],
            self.d4[3],
            self.d4[4],
            self.d4[5],
            self.d4[6],
            self.d4[7],
        )
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hyphenated_lower())
    }
}

#[cfg(feature = "backend")]
impl serde::Serialize for Guid {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hyphenated_lower())
    }
}

#[cfg(feature = "backend")]
impl<'de> serde::Deserialize<'de> for Guid {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Guid::parse_flex(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("不是有效的 GUID：{s}")))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "backend", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "backend", serde(rename_all = "kebab-case"))]
pub enum TipKind {
    KeyboardLayout,
    TextService,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ParsedTipString {
    pub canonical: String,
    pub language_id: u16,
    pub kind: TipKind,
    pub processor_clsid: Guid,
    pub profile_guid: Guid,
    pub keyboard_layout_id: u32,
}

impl ParsedTipString {
    pub fn try_parse(raw: &str) -> Option<Self> {
        if raw.trim().is_empty() || raw.len() > MAX_TIP_LENGTH {
            return None;
        }
        let trimmed = raw.trim();
        if !trimmed.is_ascii() {
            return None;
        }
        let (lang_part, rest) = trimmed.split_once(':')?;
        let lang_hex = strip_optional_hex_prefix(lang_part);
        if lang_hex.len() != 4 || !is_all_ascii_hex(lang_hex) {
            return None;
        }
        let language_id = u16::from_str_radix(lang_hex, 16).ok()?;

        if rest.starts_with('{') {
            if rest.len() != 76 {
                return None;
            }
            let clsid = Guid::parse_braced(&rest[..38])?;
            let profile = Guid::parse_braced(&rest[38..])?;
            return Some(Self {
                canonical: Self::canonical_text_service(language_id, clsid, profile),
                language_id,
                kind: TipKind::TextService,
                processor_clsid: clsid,
                profile_guid: profile,
                keyboard_layout_id: 0,
            });
        }

        let klid_hex = strip_optional_hex_prefix(rest);
        if klid_hex.len() != 8 || !is_all_ascii_hex(klid_hex) {
            return None;
        }
        let keyboard_layout_id = u32::from_str_radix(klid_hex, 16).ok()?;
        Some(Self {
            canonical: Self::canonical_keyboard(language_id, keyboard_layout_id),
            language_id,
            kind: TipKind::KeyboardLayout,
            processor_clsid: Guid::EMPTY,
            profile_guid: Guid::EMPTY,
            keyboard_layout_id,
        })
    }

    pub fn canonical_keyboard(language_id: u16, keyboard_layout_id: u32) -> String {
        format!("{language_id:04X}:{keyboard_layout_id:08X}")
    }

    pub fn canonical_text_service(
        language_id: u16,
        processor_clsid: Guid,
        profile_guid: Guid,
    ) -> String {
        format!(
            "{language_id:04X}:{}{}",
            processor_clsid.to_braced_upper(),
            profile_guid.to_braced_upper()
        )
    }

    pub fn require_canonical(raw: &str) -> Result<String, String> {
        Self::try_parse(raw)
            .map(|parsed| parsed.canonical)
            .ok_or_else(|| format!("不是有效的输入法标识：{raw}"))
    }

    pub fn to_assembly_item_value(&self) -> String {
        if self.kind == TipKind::KeyboardLayout {
            let layout = Guid::keyboard_layout(self.keyboard_layout_id);
            format!(
                "{}{}",
                Guid::EMPTY.to_braced_upper(),
                layout.to_braced_upper()
            )
        } else {
            format!(
                "{}{}",
                self.processor_clsid.to_braced_upper(),
                self.profile_guid.to_braced_upper()
            )
        }
    }

    pub fn try_parse_assembly_item(language_id: u16, raw: &str) -> Option<Self> {
        if raw.trim().is_empty() || !raw.is_ascii() || raw.len() != 76 {
            return None;
        }
        let first = Guid::parse_braced(&raw[..38])?;
        let second = Guid::parse_braced(&raw[38..])?;
        if first.is_empty() {
            let layout_id = second.read_keyboard_layout_id();
            Some(Self {
                canonical: Self::canonical_keyboard(language_id, layout_id),
                language_id,
                kind: TipKind::KeyboardLayout,
                processor_clsid: Guid::EMPTY,
                profile_guid: Guid::EMPTY,
                keyboard_layout_id: layout_id,
            })
        } else {
            Some(Self {
                canonical: Self::canonical_text_service(language_id, first, second),
                language_id,
                kind: TipKind::TextService,
                processor_clsid: first,
                profile_guid: second,
                keyboard_layout_id: 0,
            })
        }
    }

    /// Windows stores Preload entries as eight uppercase hexadecimal digits.
    pub fn preload_value(&self) -> String {
        if self.kind == TipKind::KeyboardLayout {
            format!("{:08X}", self.keyboard_layout_id)
        } else {
            format!("{:08X}", self.language_id)
        }
    }

    pub fn try_parse_preload_value(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !is_all_ascii_hex(trimmed) {
            return None;
        }
        let klid = u32::from_str_radix(trimmed, 16).ok()?;
        Some(Self::canonical_keyboard((klid & 0xFFFF) as u16, klid))
    }

    /// Windows stores SortOrder language IDs as eight uppercase hexadecimal digits.
    pub fn sort_order_language_value(language_id: u16) -> String {
        format!("{language_id:08X}")
    }

    pub fn try_parse_language_key(raw: &str) -> Option<u16> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let hex = strip_optional_hex_prefix(trimmed);
        if hex.is_empty() || !is_all_ascii_hex(hex) {
            return None;
        }
        u16::from_str_radix(hex, 16).ok()
    }
}

fn strip_optional_hex_prefix(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        rest
    } else {
        raw
    }
}

fn is_all_ascii_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_hex_u8(s: &str) -> Option<u8> {
    if s.len() != 2 || !is_all_ascii_hex(s) {
        return None;
    }
    u8::from_str_radix(s, 16).ok()
}

fn parse_hex_u16(s: &str) -> Option<u16> {
    if s.len() != 4 || !is_all_ascii_hex(s) {
        return None;
    }
    u16::from_str_radix(s, 16).ok()
}

fn parse_hex_u32(s: &str) -> Option<u32> {
    if s.len() != 8 || !is_all_ascii_hex(s) {
        return None;
    }
    u32::from_str_radix(s, 16).ok()
}
