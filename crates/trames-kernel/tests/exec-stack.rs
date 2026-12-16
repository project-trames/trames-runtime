// SPDX-License-Identifier: GPL-3.0-or-later
use trames_kernel::image::{
    argument_bytes, import, Entry, Error, DEFAULT_STACK, EXEC_STRING_BYTES,
};

fn spec(soft: u64) -> Entry<'static> {
    Entry {
        top: 1 << 40,
        soft,
        filename: Some(b"/bin/p"),
        platform: b"aarch64",
        ids: [1, 2, 3, 4],
        secure: true,
        capabilities: (1, 2, None),
        entry: 0x4000,
        interpreter_base: 0,
        phdr: None,
        phnum: 0,
        extra: &[],
    }
}

#[test]
fn soft_limit_scales_and_charges_the_filename_terminators_and_all_pointers() {
    for (soft, limit) in [
        (256 << 10, 131072),
        (DEFAULT_STACK, 2 << 20),
        (16 << 20, 4 << 20),
        (u64::MAX, 6 << 20),
    ] {
        assert_eq!(argument_bytes(soft), limit);
        let entry = spec(soft);
        let count = limit / EXEC_STRING_BYTES;
        let mut values = vec![vec![b'a'; EXEC_STRING_BYTES - 1]; count];
        let final_len = EXEC_STRING_BYTES - 1 - count * 8 - b"/bin/p\0".len();
        values.last_mut().unwrap().truncate(final_len);
        let build =
            |v: &[Vec<u8>]| entry.build(1, count - 1, v.iter().map(Vec::as_slice), [71; 16]);
        let stack = build(&values).unwrap();
        assert_eq!(stack.sp % 16, 0);
        assert_eq!(stack.environment.1 + 7, entry.top);
        assert_eq!(stack.arguments.1, stack.environment.0);
        assert_eq!(&stack.bytes[stack.bytes.len() - 7..], b"/bin/p\0");
        values.last_mut().unwrap().push(1);
        assert!(matches!(build(&values), Err(Error::Arguments(_))));
    }
}

#[test]
fn count_faults_precede_strings_and_empty_argv_gets_one_empty_entry() {
    let bad = import(
        [8, 24],
        DEFAULT_STACK,
        b"x",
        |at| match at {
            8 => Ok(1),
            16 => Ok(0),
            _ => Err(14),
        },
        |_, _| panic!(),
        |_, _| panic!(),
        |e| e,
    );
    assert_eq!(bad, Err(14));
    let mut seen = Vec::new();
    let counts = import(
        [0, 8],
        DEFAULT_STACK,
        b"x",
        |at| Ok(if at == 8 { 1 } else { 0 }),
        |at, max| {
            assert_eq!((at, max), (1, 131072));
            Ok(vec![0xff])
        },
        |env, s| {
            seen.push((env, s));
            Ok(())
        },
        |e| e,
    );
    assert_eq!(counts, Ok([1, 1]));
    assert_eq!(seen, [(true, vec![0xff]), (false, vec![])]);
}

#[test]
fn reject_bad_counts_and_keep_non_utf8_data_and_empty_arguments() {
    let entry = spec(DEFAULT_STACK);
    let values = [b"\xff".as_slice(), b"", b"a=b"];
    for counts in [(0, 3), (usize::MAX, 2), (2, 0), (2, 2)] {
        assert!(matches!(
            entry.build(counts.0, counts.1, values.into_iter(), [17; 16]),
            Err(Error::Arguments(_))
        ));
    }
    let plan = entry.build(2, 1, values.into_iter(), [17; 16]).unwrap();
    let at = (plan.arguments.0 - plan.sp) as usize;
    assert_eq!(&plan.bytes[at..at + 7], b"\xff\0\0a=b\0");
    assert_eq!(plan.arguments.1, plan.arguments.0 + 3);
    assert_eq!(plan.auxv().last(), Some(&0));
}
