//! Resolution checks shared by the WIA code. No driver calls here, so they can
//! be tested on any platform.

/// Lowest and highest DPI the CLI accepts.
pub const MINIMUM_DPI: u32 = 50;
pub const MAXIMUM_DPI: u32 = 1200;

/// Write `dpi` to both axes, then read both back after all writes. A driver may
/// change one axis while setting the other, so never trust a single write.
pub fn configure<E>(
    dpi: u32,
    mut write: impl FnMut(usize, u32) -> Result<(), E>,
    mut read: impl FnMut(usize) -> Result<u32, E>,
    unsupported: impl Fn() -> E,
) -> Result<(), E> {
    for axis in 0..2 {
        write(axis, dpi)?;
    }
    for axis in 0..2 {
        if read(axis)? != dpi {
            return Err(unsupported());
        }
    }
    Ok(())
}

/// Check a WIA resolution capability vector.
///
/// For a range, `values` is `[min, nominal, max, step]`. For a list, it is
/// `[count, nominal, choice...]`. Malformed reports count as unsupported.
pub fn supported(dpi: u32, range: bool, values: &[i32]) -> bool {
    let Ok(dpi) = i32::try_from(dpi) else {
        return false;
    };
    if range {
        matches!(values, [min, _, max, step]
            if *step > 0 && dpi >= *min && dpi <= *max
                && (i64::from(dpi) - i64::from(*min)) % i64::from(*step) == 0)
    } else {
        match values {
            [count, _, choices @ ..] if *count >= 0 && *count as usize == choices.len() => {
                choices.contains(&dpi)
            }
            _ => false,
        }
    }
}

/// The DPI values a capability vector allows, for error messages.
pub fn choices(range: bool, values: &[i32]) -> Vec<i32> {
    if range {
        if let [min, _, max, step] = values
            && *step > 0
            && min <= max
        {
            return (*min..=*max).step_by(*step as usize).take(64).collect();
        }
        vec![]
    } else {
        match values {
            [count, _, choices @ ..] if *count >= 0 && *count as usize == choices.len() => {
                choices.to_vec()
            }
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_and_range_reports() {
        assert!(supported(300, false, &[3, 200, 150, 300, 600]));
        assert!(!supported(300, false, &[2, 200, 150, 600]));
        assert!(!supported(300, false, &[20, 200, 300]));
        assert!(supported(300, true, &[100, 200, 600, 100]));
        assert!(supported(150, true, &[75, 150, 600, 75]));
        assert!(!supported(300, true, &[75, 150, 600, 100]));
        assert!(!supported(300, true, &[100, 200, 600, 0]));
        assert_eq!(choices(false, &[2, 0, 150, 300]), vec![150, 300]);
        assert_eq!(choices(true, &[100, 0, 300, 100]), vec![100, 200, 300]);
    }

    #[test]
    fn both_axes_are_rechecked_after_writing() {
        use std::cell::RefCell;
        // A driver that resets X when Y is written.
        let axes = RefCell::new([0u32; 2]);
        let result = configure(
            300,
            |axis, value| {
                let mut a = axes.borrow_mut();
                a[axis] = value;
                if axis == 1 {
                    a[0] = 200;
                }
                Ok::<_, ()>(())
            },
            |axis| Ok(axes.borrow()[axis]),
            || (),
        );
        assert!(result.is_err());
        // A well-behaved driver.
        let axes = RefCell::new([0u32; 2]);
        configure(
            300,
            |axis, value| {
                axes.borrow_mut()[axis] = value;
                Ok::<_, ()>(())
            },
            |axis| Ok(axes.borrow()[axis]),
            || (),
        )
        .unwrap();
        assert_eq!(*axes.borrow(), [300, 300]);
    }
}
