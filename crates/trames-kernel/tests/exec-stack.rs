// SPDX-License-Identifier: GPL-3.0-or-later
use trames_kernel::image::{
    argument_bytes, Entry, Error, Import, DEFAULT_STACK, EXEC_STRING_BYTES,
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
    use trames_kernel::user_access::Failure;
    let bad = Import::default().vectors::<()>(
        [8, 24],
        DEFAULT_STACK,
        b"x",
        |at, out| {
            let word = match at {
                8 => 1u64,
                16 => 0,
                24 => return Err(Failure::Error(14)),
                _ => panic!("a string was read before counting envp"),
            };
            out.copy_from_slice(&word.to_le_bytes());
            Ok(())
        },
        |_, _| panic!("invalid vector published a string"),
    );
    assert!(matches!(bad, Err(Failure::Error(14))));
    let mut seen = Vec::new();
    let counts = Import::default().vectors::<()>(
        [0, 8],
        DEFAULT_STACK,
        b"x",
        |at, out| {
            match at {
                8 => out.copy_from_slice(&1u64.to_le_bytes()),
                16 => out.fill(0),
                1 => out[..2].copy_from_slice(&[0xff, 0]),
                _ => panic!("unexpected input {at}"),
            }
            Ok(())
        },
        |env, s| {
            seen.push((env, s));
            Ok(())
        },
    );
    assert!(matches!(counts, Ok([1, 1])));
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
