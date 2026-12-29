// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize, Serializer};
use std::fmt;

/// Mirrors the Python `ToolType(IntFlag)` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ToolType(pub u8);

impl ToolType {
    pub const NONE: ToolType = ToolType(0);
    pub const FOR_SELF: ToolType = ToolType(1);
    pub const FOR_PROMETHEUS: ToolType = ToolType(2);
    pub const FOR_DATA_PATTERNS: ToolType = ToolType(4);
    pub const EXPERIMENTAL: ToolType = ToolType(8);
    pub const DYNAMIC_REMOTE_TOOLS: ToolType = ToolType(16);

    pub const ALL: [(&'static str, ToolType); 5] = [
        ("FOR_SELF", Self::FOR_SELF),
        ("FOR_PROMETHEUS", Self::FOR_PROMETHEUS),
        ("FOR_DATA_PATTERNS", Self::FOR_DATA_PATTERNS),
        ("EXPERIMENTAL", Self::EXPERIMENTAL),
        ("DYNAMIC_REMOTE_TOOLS", Self::DYNAMIC_REMOTE_TOOLS),
    ];

    pub fn contains(self, other: ToolType) -> bool {
        (self.0 & other.0) != 0
    }

    pub fn union(self, other: ToolType) -> ToolType {
        ToolType(self.0 | other.0)
    }

    pub fn from_name(name: &str) -> Option<ToolType> {
        let upper = name.trim().to_ascii_uppercase();
        Self::ALL
            .iter()
            .find(|(n, _)| *n == upper)
            .map(|(_, t)| *t)
    }

    /// Parse a Python-compatible server_mode value: integer bitmask, or a
    /// `,`/`|`-separated list of flag names (case-insensitive).
    pub fn parse_mode(s: &str) -> Result<ToolType, String> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(ToolType::FOR_SELF);
        }
        if let Ok(num) = trimmed.parse::<i64>() {
            return Ok(ToolType(num as u8));
        }
        let mut mode = ToolType::NONE;
        for part in trimmed.split([',', '|']) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            match Self::from_name(part) {
                Some(t) => mode = mode.union(t),
                None => return Err(format!("Unknown tool type: {part}")),
            }
        }
        Ok(mode)
    }

    pub fn names(self) -> Vec<&'static str> {
        Self::ALL
            .iter()
            .filter(|(_, t)| self.contains(*t))
            .map(|(n, _)| *n)
            .collect()
    }

    pub fn as_config_string(self) -> String {
        self.names().join(",")
    }
}

impl Serialize for ToolType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_config_string())
    }
}

impl<'de> Deserialize<'de> for ToolType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ToolTypeVisitor;
        impl<'de> Visitor<'de> for ToolTypeVisitor {
            type Value = ToolType;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a tool mode name list or bitmask integer")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                ToolType::parse_mode(v).map_err(E::custom)
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(ToolType(v as u8))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(ToolType(v as u8))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(ToolType::FOR_SELF)
            }
        }
        deserializer.deserialize_any(ToolTypeVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names_and_ints() {
        assert_eq!(ToolType::parse_mode("FOR_SELF").unwrap(), ToolType::FOR_SELF);
        assert_eq!(
            ToolType::parse_mode("for_self,FOR_DATA_PATTERNS").unwrap(),
            ToolType::FOR_SELF.union(ToolType::FOR_DATA_PATTERNS)
        );
        assert_eq!(ToolType::parse_mode("FOR_SELF|FOR_PROMETHEUS").unwrap().0, 3);
        assert_eq!(ToolType::parse_mode("5").unwrap().0, 5);
    }

    #[test]
    fn serializes_names() {
        let t = ToolType::FOR_SELF.union(ToolType::FOR_DATA_PATTERNS);
        assert_eq!(t.as_config_string(), "FOR_SELF,FOR_DATA_PATTERNS");
    }
}
