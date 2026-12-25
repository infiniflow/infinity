use super::md5_hex;

#[test]
fn known_vectors() {
    assert_eq!(md5_hex(""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(md5_hex("abc"), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(md5_hex("abcdddde"), "715cc26be655caccf2245bfd896f5b93");
}
