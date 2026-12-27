use super::*;

fn cursor(position: u32) -> RingBufferIterator {
    RingBufferIterator::new(RingBufferIterator::new_buffer(), position)
}

#[test]
fn increment_wraps_at_buffer_end() {
    let mut iter = cursor((PG_MSG_BUFFER_SIZE - 1) as u32);
    iter.increment();
    assert_eq!(iter.position(), 0);

    iter.increment_by(PG_MSG_BUFFER_SIZE * 2 + 3);
    assert_eq!(iter.position(), 3);
}

#[test]
fn equality_requires_the_same_buffer() {
    let a = cursor(7);
    let b = cursor(7);
    let c = a.clone();

    assert!(a.equal(&c));
    assert!(!a.equal(&b), "different backing buffers are never equal");

    let mut d = a.clone();
    d.increment();
    assert!(!a.equal(&d));
}

#[test]
fn distance_is_signed_and_does_not_wrap() {
    let begin = cursor(10);
    let end = cursor(3);
    assert_eq!(RingBufferIterator::distance(&begin, &end), -7);

    let wrapped = cursor((PG_MSG_BUFFER_SIZE - 2) as u32);
    assert_eq!(RingBufferIterator::distance(&wrapped, &cursor(2)), -4092);
}

#[test]
fn find_and_copy_walk_around_the_wrap() {
    let begin = cursor((PG_MSG_BUFFER_SIZE - 3) as u32);
    let mut writer = begin.clone();
    RingBufferIterator::copy_n_from_slice(b"aXbc", &mut writer);

    let end = {
        let mut iter = begin.clone();
        iter.increment_by(4);
        iter
    };

    let found = RingBufferIterator::find(&begin, &end, b'X');
    assert_eq!(found.position(), (PG_MSG_BUFFER_SIZE - 2) as u32);

    let mut text = String::new();
    RingBufferIterator::copy_to_string(&begin, &end, &mut text);
    assert_eq!(text, "aXbc");
}

#[test]
fn copy_n_to_bytes_and_string_wrap() {
    let begin = cursor((PG_MSG_BUFFER_SIZE - 2) as u32);
    let mut writer = begin.clone();
    RingBufferIterator::copy_n_from_slice(b"wxyz", &mut writer);

    assert_eq!(RingBufferIterator::copy_n_to_bytes(&begin, 4), b"wxyz");
    assert_eq!(RingBufferIterator::copy_n_to_string(&begin, 4), "wxyz");
}

#[test]
fn copy_n_from_slice_does_not_move_the_cursor() {
    let mut iter = cursor((PG_MSG_BUFFER_SIZE - 1) as u32);
    RingBufferIterator::copy_n_from_slice(b"ab", &mut iter);

    assert_eq!(iter.position(), (PG_MSG_BUFFER_SIZE - 1) as u32);
    assert_eq!(iter.dereference(), b'a');
    iter.increment();
    assert_eq!(iter.dereference(), b'b');
}
