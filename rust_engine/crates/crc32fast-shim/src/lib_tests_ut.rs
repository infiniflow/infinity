    use super::*;

    #[test]
    fn standard_check_value() {
        // The canonical CRC-32/ISO-HDLC check value for "123456789".
        assert_eq!(hash(b"123456789"), 0xCBF4_3926);
        assert_eq!(hash(b""), 0x0000_0000);
    }

    #[test]
    fn incremental_matches_one_shot() {
        let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        let expected = hash(&data);
        for split in [0, 1, 4, 7, 8, 9, 100, 999, 1000] {
            let mut hasher = Hasher::new();
            hasher.update(&data[..split]);
            hasher.update(&data[split..]);
            assert_eq!(hasher.finalize(), expected, "split at {split}");
        }
    }

    /// `combine` must equal hashing both messages back to back, which is the
    /// property `flate2` relies on when it concatenates deflate streams.
    #[test]
    fn combine_matches_concatenation() {
        let first = b"the quick brown fox";
        let second = b" jumps over the lazy dog";
        let mut a = Hasher::new();
        a.update(first);
        let mut b = Hasher::new();
        b.update(second);
        a.combine(&b);

        let mut expected = Hasher::new();
        expected.update(first);
        expected.update(second);
        assert_eq!(a.finalize(), expected.finalize());
    }

    /// A zero-length `other` leaves the checksum alone.
    #[test]
    fn combine_with_empty_other_is_identity() {
        let mut a = Hasher::new();
        a.update(b"abc");
        let before = a.clone().finalize();
        a.combine(&Hasher::new());
        assert_eq!(a.finalize(), before);
    }

    #[test]
    fn reset_starts_over() {
        let mut hasher = Hasher::new();
        hasher.update(b"garbage");
        hasher.reset();
        hasher.update(b"123456789");
        assert_eq!(hasher.finalize(), 0xCBF4_3926);
    }
