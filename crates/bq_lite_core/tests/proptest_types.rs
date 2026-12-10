use bq_lite_core::coercion::{can_implicitly_coerce, cast_value, common_supertype};
use bq_lite_core::{BqErrorKind, BqNumeric, BqType, BqValue, RangeElementType, StructField};
use proptest::prelude::*;

fn all_scalar_types() -> Vec<BqType> {
    vec![
        BqType::UntypedNull,
        BqType::Bool,
        BqType::Int64,
        BqType::Float64,
        BqType::Numeric,
        BqType::BigNumeric,
        BqType::String,
        BqType::Bytes,
        BqType::Date,
        BqType::Datetime,
        BqType::Time,
        BqType::Timestamp,
        BqType::Interval,
        BqType::Json,
        BqType::Geography,
        BqType::Range(RangeElementType::Date),
        BqType::Range(RangeElementType::Datetime),
        BqType::Range(RangeElementType::Timestamp),
    ]
}

fn arb_scalar_type() -> impl Strategy<Value = BqType> {
    prop::sample::select(all_scalar_types())
}

fn arb_bq_type() -> impl Strategy<Value = BqType> {
    arb_scalar_type().prop_recursive(2, 12, 3, |inner| {
        prop_oneof![
            // Enforce BigQuery's no-ARRAY<ARRAY<T>> invariant in generated types.
            inner
                .clone()
                .prop_filter_map("BigQuery forbids ARRAY<ARRAY<T>>", |elem| {
                    BqType::array(elem).ok()
                }),
            prop::collection::vec(inner, 1..=3).prop_map(|tys| {
                BqType::structure(tys.into_iter().map(StructField::anonymous).collect())
            }),
        ]
    })
}

#[test]
fn exhaustive_scalar_coercion_lattice_invariants() {
    let scalars = all_scalar_types();

    for a in &scalars {
        // Reflexivity & idempotence.
        assert!(can_implicitly_coerce(a, a), "reflexivity failed for {a}");
        assert_eq!(common_supertype(&[a.clone(), a.clone()]).unwrap(), *a);

        // UntypedNull is bottom.
        assert!(can_implicitly_coerce(&BqType::UntypedNull, a));
        assert_eq!(
            can_implicitly_coerce(a, &BqType::UntypedNull),
            *a == BqType::UntypedNull
        );

        for b in &scalars {
            let ab = common_supertype(&[a.clone(), b.clone()]).ok();
            let ba = common_supertype(&[b.clone(), a.clone()]).ok();

            // Commutativity of supertype.
            assert_eq!(ab, ba, "commutativity failed for ({a}, {b})");

            // Consistency between can_implicitly_coerce and common_supertype.
            if *b != BqType::UntypedNull {
                assert_eq!(
                    can_implicitly_coerce(a, b),
                    ab.as_ref() == Some(b),
                    "coercion/supertype mismatch for ({a}, {b}): supertype={ab:?}"
                );
            }

            // Upper-bound soundness.
            if let Some(ref sup) = ab {
                assert!(
                    can_implicitly_coerce(a, sup) && can_implicitly_coerce(b, sup),
                    "supertype {sup} is not an upper bound of ({a}, {b})"
                );
            }

            for c in &scalars {
                // Transitivity of implicit coercion.
                if can_implicitly_coerce(a, b) && can_implicitly_coerce(b, c) {
                    assert!(
                        can_implicitly_coerce(a, c),
                        "transitivity failed for {a} -> {b} -> {c}"
                    );
                }

                // Associativity of common_supertype.
                let left = ab
                    .as_ref()
                    .and_then(|s| common_supertype(&[s.clone(), c.clone()]).ok());
                let right = common_supertype(&[b.clone(), c.clone()])
                    .ok()
                    .and_then(|s| common_supertype(&[a.clone(), s]).ok());
                assert_eq!(left, right, "associativity failed for ({a}, {b}, {c})");

                // Least upper bound.
                if let Some(ref sup) = ab {
                    if can_implicitly_coerce(a, c) && can_implicitly_coerce(b, c) {
                        assert!(
                            can_implicitly_coerce(sup, c),
                            "{sup} is not least upper bound of ({a}, {b}) under {c}"
                        );
                    }
                }
            }
        }
    }
}

proptest! {
    #[test]
    fn numeric_add_sub_roundtrip_matches_exact_scaled_i128(
        a in -1_000_000_000_000i128..1_000_000_000_000i128,
        b in -1_000_000_000_000i128..1_000_000_000_000i128,
    ) {
        let na = BqNumeric::from_scaled(a).unwrap();
        let nb = BqNumeric::from_scaled(b).unwrap();
        let sum = na.checked_add(nb).unwrap();
        let back = sum.checked_sub(nb).unwrap();
        prop_assert_eq!(back, na);
    }

    #[test]
    fn numeric_display_parse_roundtrips(raw in -10_000_000_000_000_000i128..10_000_000_000_000_000i128) {
        let n = BqNumeric::from_scaled(raw).unwrap();
        let parsed: BqNumeric = n.to_string().parse().unwrap();
        prop_assert_eq!(parsed, n);
    }

    #[test]
    fn arbitrary_string_cast_to_int64_never_panics(s in ".*") {
        let res = cast_value(BqValue::String(s), &BqType::Int64);
        if let Err(err) = res {
            prop_assert_eq!(err.kind, BqErrorKind::Semantic);
        }
    }

    #[test]
    fn supertype_with_untyped_null_is_identity(ty in arb_bq_type()) {
        prop_assert_eq!(
            &common_supertype(&[BqType::UntypedNull, ty.clone()]).unwrap(),
            &ty
        );
        prop_assert_eq!(
            common_supertype(&[ty.clone(), BqType::UntypedNull]).unwrap(),
            ty
        );
    }

    #[test]
    fn composite_coercion_lattice_laws_hold(
        a in arb_bq_type(),
        b in arb_bq_type(),
        c in arb_bq_type(),
    ) {
        prop_assert!(can_implicitly_coerce(&a, &a));
        prop_assert_eq!(&common_supertype(&[a.clone(), a.clone()]).unwrap(), &a);

        let ab = common_supertype(&[a.clone(), b.clone()]).ok();
        let ba = common_supertype(&[b.clone(), a.clone()]).ok();
        prop_assert_eq!(&ab, &ba);

        if b != BqType::UntypedNull {
            prop_assert_eq!(can_implicitly_coerce(&a, &b), ab.as_ref() == Some(&b));
        }

        if let Some(ref sup) = ab {
            prop_assert!(can_implicitly_coerce(&a, sup));
            prop_assert!(can_implicitly_coerce(&b, sup));
            if can_implicitly_coerce(&a, &c) && can_implicitly_coerce(&b, &c) {
                prop_assert!(can_implicitly_coerce(sup, &c));
            }
        }

        if can_implicitly_coerce(&a, &b) && can_implicitly_coerce(&b, &c) {
            prop_assert!(can_implicitly_coerce(&a, &c));
        }

        let left = ab
            .as_ref()
            .and_then(|s| common_supertype(&[s.clone(), c.clone()]).ok());
        let right = common_supertype(&[b, c])
            .ok()
            .and_then(|s| common_supertype(&[a, s]).ok());
        prop_assert_eq!(left, right);
    }
}
