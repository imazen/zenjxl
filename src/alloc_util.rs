//! Allocation helpers honoring the [`AllocPreference`] policy per call site.
//!
//! A JXL decode mixes two allocation regimes:
//!
//! * **Big, untrusted-sized buffers** (the full-image / per-frame output pixel
//!   buffer, sized from the decoded header dimensions) default to the
//!   *fallible* `try_reserve` path — a malicious header can demand gigabytes,
//!   so we want a graceful [`JxlError::OutOfMemory`] rather than an abort.
//! * **Small, bounded scratch** (when present) defaults to the *infallible*
//!   `vec!` path — a single `calloc` is faster and the size is bounded, not
//!   attacker-controlled in any unbounded way.
//!
//! [`AllocPreference`] is a **3-mode, per-site override** of that default:
//! `Fallible` / `Infallible` force one path everywhere; `CodecDefault` (and any
//! future `#[non_exhaustive]` variant) keeps each site's own default. The helper
//! signatures therefore take the caller's preference *and* the site default, and
//! resolve them together.
//!
//! The heavy VarDCT / modular pass buffers are allocated inside the
//! `zenjxl-decoder` dependency, which this preference cannot reach; it governs
//! only the wrapper-owned output buffers (see `decode.rs` / `codec.rs`).
//!
//! [`AllocPreference`]: zencodec::resources::AllocPreference

#[cfg(test)]
use alloc::vec::Vec;
#[cfg(test)]
use whereat::{At, at};

#[cfg(test)]
use crate::error::JxlError;

/// Resolve the 3-mode [`AllocPreference`](zencodec::resources::AllocPreference) against
/// THIS site's default fallibility.
///
/// * [`Fallible`](zencodec::resources::AllocPreference::Fallible) → always `true`.
/// * [`Infallible`](zencodec::resources::AllocPreference::Infallible) → always `false`.
/// * [`CodecDefault`](zencodec::resources::AllocPreference::CodecDefault) (and any future
///   `#[non_exhaustive]` variant) → the site default, unchanged.
#[inline]
#[must_use]
pub(crate) fn resolve_fallible(
    pref: zencodec::resources::AllocPreference,
    site_default_fallible: bool,
) -> bool {
    match pref {
        zencodec::resources::AllocPreference::Fallible => true,
        zencodec::resources::AllocPreference::Infallible => false,
        _ => site_default_fallible,
    }
}

/// Allocate `n` zeroed bytes, honoring the per-site fallibility.
///
/// `pref` is the caller's [`AllocPreference`](zencodec::resources::AllocPreference);
/// `site_default_fallible` is this site's default when `pref` is `CodecDefault`.
///
/// * fallible → allocator-zeroed storage, returning
///   [`JxlError::OutOfMemory`] on allocation failure.
/// * infallible → `vec![0u8; n]` (single `calloc`, aborts on OOM).
#[cfg(test)]
pub(crate) fn alloc_zeroed(
    pref: zencodec::resources::AllocPreference,
    site_default_fallible: bool,
    n: usize,
) -> Result<Vec<u8>, At<JxlError>> {
    bytemuck::allocation::try_zeroed_vec(n).map_err(|()| {
        if !resolve_fallible(pref, site_default_fallible) {
            let layout = core::alloc::Layout::array::<u8>(n).expect("capacity overflow");
            alloc::alloc::handle_alloc_error(layout);
        }
        at!(JxlError::OutOfMemory(alloc::format!(
            "out of memory allocating {n} bytes"
        )))
    })
}

/// Allocate an empty `Vec<u8>` with reserved capacity for `cap` bytes, honoring
/// the per-site fallibility (for the `Vec::with_capacity` + extend sites).
///
/// `pref` is the caller's [`AllocPreference`](zencodec::resources::AllocPreference);
/// `site_default_fallible` is this site's default when `pref` is `CodecDefault`.
///
/// * fallible → `try_reserve_exact`, returning [`JxlError::OutOfMemory`] on
///   allocation failure.
/// * infallible → `Vec::with_capacity(cap)` (aborts on OOM).
///
/// The returned `Vec` is empty (length 0); the caller fills it.
///
/// Currently unused at the wrapper decode level (zenjxl's untrusted decode
/// allocations are all zeroed output buffers handled by [`alloc_zeroed`]); kept
/// alongside it so future `Vec::with_capacity` + extend decode sites can honor
/// the same preference.
#[cfg(test)]
pub(crate) fn vec_with_capacity(
    pref: zencodec::resources::AllocPreference,
    site_default_fallible: bool,
    cap: usize,
) -> Result<Vec<u8>, At<JxlError>> {
    if resolve_fallible(pref, site_default_fallible) {
        let mut v = Vec::new();
        v.try_reserve_exact(cap).map_err(|_| {
            at!(JxlError::OutOfMemory(alloc::format!(
                "out of memory allocating {cap} bytes"
            )))
        })?;
        Ok(v)
    } else {
        Ok(Vec::with_capacity(cap))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zencodec::resources::AllocPreference;

    // `CodecDefault` keeps each site's own default fallibility.

    #[test]
    fn codec_default_keeps_site_default_true() {
        // Big-buffer site (default fallible): CodecDefault stays fallible.
        assert!(resolve_fallible(AllocPreference::CodecDefault, true));
    }

    #[test]
    fn codec_default_keeps_site_default_false() {
        // Small-scratch site (default infallible): CodecDefault stays infallible.
        assert!(!resolve_fallible(AllocPreference::CodecDefault, false));
    }

    #[test]
    fn explicit_fallible_overrides_any_site_default() {
        assert!(resolve_fallible(AllocPreference::Fallible, false));
        assert!(resolve_fallible(AllocPreference::Fallible, true));
    }

    #[test]
    fn explicit_infallible_overrides_any_site_default() {
        assert!(!resolve_fallible(AllocPreference::Infallible, true));
        assert!(!resolve_fallible(AllocPreference::Infallible, false));
    }

    #[test]
    fn zeroed_boundaries_preserve_policy_and_growth() {
        for pref in [
            zencodec::resources::AllocPreference::CodecDefault,
            zencodec::resources::AllocPreference::Fallible,
            zencodec::resources::AllocPreference::Infallible,
        ] {
            for site in [false, true] {
                for n in [0, 1, 4095, 4096, 4097] {
                    let mut v = alloc_zeroed(pref, site, n).unwrap();
                    assert_eq!(v.len(), n);
                    assert!(v.iter().all(|&b| b == 0));
                    v.fill(7);
                    v.push(9);
                    assert!(v[..n].iter().all(|&b| b == 7));
                    assert_eq!(v[n], 9);
                }
            }
        }
    }

    #[test]
    #[should_panic(expected = "capacity overflow")]
    fn infallible_overflow_panics() {
        let _ = alloc_zeroed(
            zencodec::resources::AllocPreference::Infallible,
            false,
            usize::MAX,
        );
    }

    #[test]
    fn alloc_zeroed_all_modes_equal_bytes() {
        let a = alloc_zeroed(AllocPreference::CodecDefault, true, 4096).unwrap();
        let b = alloc_zeroed(AllocPreference::Infallible, true, 4096).unwrap();
        let c = alloc_zeroed(AllocPreference::Fallible, false, 4096).unwrap();
        assert_eq!(a.len(), 4096);
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert!(a.iter().all(|&x| x == 0));
    }

    #[test]
    fn vec_with_capacity_reserves_and_is_empty() {
        let a = vec_with_capacity(AllocPreference::Infallible, false, 1024).unwrap();
        let b = vec_with_capacity(AllocPreference::Fallible, false, 1024).unwrap();
        assert_eq!(a.len(), 0);
        assert_eq!(b.len(), 0);
        assert!(a.capacity() >= 1024);
        assert!(b.capacity() >= 1024);
    }

    #[test]
    fn alloc_zeroed_fallible_oom_returns_err() {
        // Request an impossibly large allocation; the fallible path must
        // return Err (mapped to OutOfMemory, not a configured LimitExceeded
        // cap) rather than abort.
        let r = alloc_zeroed(AllocPreference::Fallible, true, usize::MAX);
        assert!(r.is_err());
        assert!(matches!(r.unwrap_err().error(), JxlError::OutOfMemory(_)));
    }

    #[test]
    fn vec_with_capacity_fallible_oom_returns_err() {
        let r = vec_with_capacity(AllocPreference::Fallible, true, usize::MAX);
        assert!(r.is_err());
        assert!(matches!(r.unwrap_err().error(), JxlError::OutOfMemory(_)));
    }
}
