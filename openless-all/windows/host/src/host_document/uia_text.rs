use windows::Win32::UI::Accessibility::{
    TextPatternRangeEndpoint, TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum InputPosition {
    Exact(u64, u64),
    #[default]
    Unavailable,
    // A provider exposed a range, but its absolute offsets could not be proven.
    // Do not treat this as a control that only supports clipboard operations.
    Unverified,
}

impl InputPosition {
    pub(crate) fn exact(self) -> Option<(u64, u64)> {
        match self {
            Self::Exact(start, length) => Some((start, length)),
            Self::Unavailable | Self::Unverified => None,
        }
    }
}

// Keep absolute positioning within the same character budget as cursor context.
// The comparison with the document start distinguishes an exact boundary from
// a longer prefix cut off by the budget, even if the provider short-moves.
pub(super) fn bounded_position(
    order: i32,
    mut measure: impl FnMut(TextPatternRangeEndpoint, i32) -> windows::core::Result<(i32, bool)>,
) -> windows::core::Result<InputPosition> {
    const BACKWARD: i32 = -(super::MAX_BUDGET_CHARS as i32);
    let mut offset = |endpoint| -> windows::core::Result<Option<u64>> {
        let (moved, at_start) = measure(endpoint, BACKWARD)?;
        Ok((at_start && (BACKWARD..=0).contains(&moved))
            .then_some(u64::from(moved.unsigned_abs())))
    };
    if order > 0 {
        return Ok(InputPosition::Unverified);
    }
    let Some(start) = offset(TextPatternRangeEndpoint_Start)? else {
        return Ok(InputPosition::Unverified);
    };
    if order == 0 {
        return Ok(InputPosition::Exact(start, 0));
    }
    match offset(TextPatternRangeEndpoint_End)? {
        Some(end) if end > start => Ok(InputPosition::Exact(start, end - start)),
        _ => Ok(InputPosition::Unverified),
    }
}

pub(super) fn decode_bounded_utf16(units: &[u16], cap: usize) -> Result<String, &'static str> {
    if units.len() >= cap {
        return Err("caret range text may have been truncated");
    }
    String::from_utf16(units).map_err(|_| "UIA text contains invalid UTF-16")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsed_caret_measures_one_bounded_endpoint_even_at_the_limit() {
        let mut calls = 0;
        let position = bounded_position(0, |endpoint, count| {
            calls += 1;
            assert_eq!(endpoint, TextPatternRangeEndpoint_Start);
            assert_eq!(count, -4_000);
            Ok((count, true))
        });
        assert_eq!(position.unwrap(), InputPosition::Exact(4_000, 0));
        assert_eq!(calls, 1);
    }

    #[test]
    fn long_documents_and_inconsistent_providers_do_not_alias_exact_positions() {
        for invalid in [
            (-4_000, false),
            (-2, false),
            (1, true),
            (-4_001, true),
            (i32::MIN, true),
        ] {
            let result = bounded_position(-1, |endpoint, _| {
                assert_eq!(endpoint, TextPatternRangeEndpoint_Start);
                Ok(invalid)
            });
            assert_eq!(result.unwrap(), InputPosition::Unverified);
        }
        assert_eq!(
            bounded_position(0, |_, _| Ok((0, true))).unwrap(),
            InputPosition::Exact(0, 0)
        );
    }

    #[test]
    fn selection_requires_two_verified_ordered_endpoints() {
        let measure = |end| {
            bounded_position(-1, |endpoint, _| {
                Ok(if endpoint == TextPatternRangeEndpoint_Start {
                    (-5, true)
                } else {
                    end
                })
            })
            .unwrap()
        };
        assert_eq!(measure((-11, true)), InputPosition::Exact(5, 6));
        for end in [(-4_000, false), (-5, true), (-4, true)] {
            assert_eq!(measure(end), InputPosition::Unverified);
        }
        assert_eq!(
            bounded_position(1, |_, _| unreachable!()).unwrap(),
            InputPosition::Unverified
        );
    }

    #[test]
    fn character_units_need_not_equal_unicode_scalar_count() {
        for text in ["a\rb", "a\r\nb", "a\u{200e}b", "e\u{301}", "🙂👩\u{200d}💻"] {
            assert_eq!(
                decode_bounded_utf16(&text.encode_utf16().collect::<Vec<_>>(), 64).unwrap(),
                text
            );
        }
    }

    #[test]
    fn invalid_utf16_is_rejected() {
        assert!(decode_bounded_utf16(&[0xD800], 64).is_err());
        assert!(decode_bounded_utf16(&[0xDC00], 64).is_err());
    }

    #[test]
    fn saturated_or_overlong_text_is_rejected() {
        assert!(decode_bounded_utf16(&[65; 8], 8).is_err());
        assert!(decode_bounded_utf16(&[65; 9], 8).is_err());
        assert_eq!(decode_bounded_utf16(&[65; 7], 8).unwrap(), "AAAAAAA");
        assert!(decode_bounded_utf16(&[], 0).is_err());
        assert_eq!(decode_bounded_utf16(&[], 8).unwrap(), "");
    }
}
