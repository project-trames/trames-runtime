// SPDX-License-Identifier: GPL-3.0-or-later
//! The same observable operations run with the Hosted and bare stream APIs.
use super::*;
use crate::prelude::*;

struct Partial {
    data: Vec<u8>,
    interrupted: bool,
}
impl Write for Partial {
    fn write(&mut self, bytes: &[u8]) -> Result<usize> {
        if !core::mem::replace(&mut self.interrupted, true) {
            return Err(ErrorKind::Interrupted.into());
        }
        if self.data.len() == 5 {
            return Err(Error::from_raw_os_error(28));
        }
        let n = bytes.len().min(2).min(5 - self.data.len());
        self.data.extend_from_slice(&bytes[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}
#[test]
fn admitted_prefix_and_format_error_survive_interruptions() {
    let mut writer = Partial {
        data: vec![],
        interrupted: false,
    };
    let (count, result) = write_record(&mut writer, b"12345678");
    assert_eq!(count, 5);
    assert_eq!(result.unwrap_err().raw_os_error(), Some(28));
    assert_eq!(writer.data, b"12345");
    assert_eq!(write!(writer, "data").unwrap_err().raw_os_error(), Some(28));
    let mut fixed = [0; 3];
    assert_eq!(
        fixed.as_mut_slice().write_all(b"abcd").unwrap_err().kind(),
        ErrorKind::WriteZero
    );
    assert_eq!(&fixed, b"abc");
}
#[test]
fn vectored_reads_and_writes_resume_in_the_middle_of_a_buffer() {
    let mut src = [
        IoSlice::new(&[]),
        IoSlice::new(b"abc"),
        IoSlice::new(b"def"),
    ];
    let mut input = &mut src[..];
    IoSlice::advance_slices(&mut input, 2);
    let mut out = Cursor::new([0u8; 3]);
    assert_eq!(out.write_vectored(input).unwrap(), 3);
    assert_eq!(out.get_ref(), b"cde");
    assert_eq!(out.position(), 3);
    assert_eq!(out.write(b"more").unwrap(), 0);
    out.rewind().unwrap();
    let mut buf = [0; 2];
    let mut tail = [0; 3];
    let mut slices = [IoSliceMut::new(&mut buf), IoSliceMut::new(&mut tail)];
    let mut dst = &mut slices[..];
    IoSliceMut::advance_slices(&mut dst, 1);
    assert_eq!(out.read_vectored(dst).unwrap(), 3);
    assert_eq!(&buf, &[0, b'c']);
    assert_eq!(&tail, &[b'd', b'e', 0]);
}
#[test]
fn cursor_holes_failed_seek_and_limit_preserve_the_original_stream() {
    let mut file = Cursor::new(b"ab".to_vec());
    assert_eq!(file.seek(SeekFrom::End(3)).unwrap(), 5);
    file.write_all(b"tail").unwrap();
    file.seek(SeekFrom::Current(-3)).unwrap();
    file.write_all(b"X").unwrap();
    assert_eq!(file.get_ref(), b"ab\0\0\0tXil");
    assert_eq!(
        file.seek(SeekFrom::Current(i64::MIN)).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(file.stream_position().unwrap(), 7);
    file.set_position(u64::MAX);
    assert_eq!(
        file.seek(SeekFrom::Current(1)).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    assert_eq!(file.position(), u64::MAX);
    file.rewind().unwrap();
    let mut bounded = Read::take(&mut file, 2);
    let mut text = String::from("prefix");
    assert_eq!(bounded.read_to_string(&mut text).unwrap(), 2);
    assert_eq!(text, "prefixab");
    assert_eq!(bounded.limit(), 0);
    assert_eq!(bounded.read(&mut [0; 1]).unwrap(), 0);
    bounded.set_limit(1);
    assert_eq!(
        bounded.read_exact(&mut [0; 2]).unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    assert_eq!(file.position(), 3);
    assert_eq!(empty().read(&mut [0; 1]).unwrap(), 0);
    let mut invalid = &[255u8][..];
    assert_eq!(
        invalid.read_to_string(&mut text).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(text, "prefixab");
}
