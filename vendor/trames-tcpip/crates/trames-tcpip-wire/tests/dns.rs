use trames_tcpip_wire::{Error, dns::*};

fn name(s: &str) -> Name {
    s.parse().unwrap()
}
#[test]
fn binary_labels_presentation_case_and_reverse() {
    let parent = name("_HTTP._tcp.local.");
    let instance = parent.prepend(b"Cat. \\ \0\xff").unwrap();
    assert_eq!(instance, name(r"cat\.\032\\\032\000\255._http._tcp.local"));
    assert_eq!(name(&instance.to_string()).encoded(), instance.encoded());
    assert!(instance.is_within(&parent));
    assert!(!name("myhost.test").is_within(&name("host.test")));
    assert_eq!(instance.parent().unwrap(), parent);
    assert_eq!(name(".").parent(), None);
    assert_eq!(
        Name::reverse("192.0.2.10".parse().unwrap()),
        name("10.2.0.192.in-addr.arpa")
    );
    let v6 = Name::reverse("2001:db8::fe".parse().unwrap());
    assert_eq!(v6.labels().count(), 34);
    assert!(v6.to_string().starts_with("e.f."));
    assert!(v6.to_string().ends_with("8.b.d.0.1.0.0.2.ip6.arpa"));
    for bad in [
        "",
        ".x",
        "x..",
        "x..y",
        r"\4",
        r"\256",
        r"tail\",
        &"a".repeat(64),
    ] {
        assert!(bad.parse::<Name>().is_err(), "{bad}");
    }
    let longest = format!("{}{}", "x".repeat(63) + ".", ("a.".repeat(95)));
    assert_eq!(name(&longest).encoded().len(), 255);
    assert!(format!("a.{longest}").parse::<Name>().is_err());
}

#[test]
fn independent_compressed_example_and_partial_frames() {
    let m = b"\x12\x34\x81\x80\x00\x01\x00\x02\0\0\0\0\x03www\x07example\x03com\0\0\x01\0\x01\
          \xc0\x0c\0\x05\0\x01\0\0\0\x3c\0\x07\x04real\xc0\x10\
          \xc0\x2d\0\x01\0\x01\0\0\0\x1e\0\x04\xc0\0\x02\x01";
    let parsed = Message::parse(m).unwrap();
    assert_eq!(parsed.answers[1].name, name("REAL.example.com"));
    assert_eq!(parsed.answers[1].data, Data::A([192, 0, 2, 1].into()));
    assert_eq!(parsed.encode().unwrap(), m);
    let mut framed = frame(m).unwrap();
    for end in 0..framed.len() {
        assert_eq!(stream_message(&framed[..end]), Ok(None));
    }
    framed.extend_from_within(..);
    assert_eq!(stream_message(&framed), Ok(Some(&m[..])));
    for end in 0..m.len() {
        assert!(Message::parse(&m[..end]).is_err());
    }
    assert_eq!(stream_message(&[0, 11]), Err(Error::Invalid));
    assert_eq!(frame(&vec![0; 65536]), Err(Error::TooLarge));
    assert!(frame(&[0; 11]).is_err());
    for limit in 33..m.len() {
        let short = parsed.encode_response(limit).unwrap();
        let tc = Message::parse(&short).unwrap();
        assert!(short.len() <= limit);
        assert_ne!(tc.flags & TC, 0);
        assert_eq!(tc.answers, parsed.answers[..tc.answers.len()]);
        assert_eq!(tc.questions, parsed.questions);
    }
    assert_eq!(parsed.encode_response(32), Err(Error::TooLarge));
}

#[test]
fn structured_records_all_sections_and_binary_text() {
    let host = name("test.example");
    let r = |data| Record::new(host.clone(), 234, data);
    let mut msg = Message::query(1, Question::new(host.clone(), rr::ANY));
    msg.flags = QR | AA;
    msg.answers = vec![
        r(Data::Aaaa("fd12::a".parse().unwrap())),
        r(Data::Ptr(name("other.example"))),
        r(Data::Mx {
            preference: 7,
            exchange: host.clone(),
        }),
        r(Data::Txt(vec![vec![], vec![0, 255], b"x=y".to_vec()])),
        r(Data::Srv {
            priority: 2,
            weight: 5,
            port: 443,
            target: host.clone(),
        }),
    ];
    msg.answers[2].class |= HIGH_BIT;
    msg.authorities = vec![
        r(Data::Ns(host.clone())),
        r(Data::Soa(Soa {
            primary: host.clone(),
            mailbox: name("admin.example"),
            serial: 5,
            refresh: 10,
            retry: 15,
            expire: 120,
            minimum: 30,
        })),
    ];
    msg.additionals.push(Record {
        name: Name::root(),
        class: 1232,
        ttl: 0,
        data: Data::Other(rr::OPT, vec![]),
    });
    let p = msg.encode().unwrap();
    assert_eq!(Message::parse(&p), Ok(msg.clone()));
    assert!(
        p.windows(host.encoded().len())
            .filter(|w| *w == host.encoded())
            .count()
            >= 2
    );
    msg.answers.push(r(Data::Txt(vec![vec![0; 256]])));
    assert_eq!(msg.encode(), Err(Error::Invalid));
}

#[test]
fn bad_offsets_lengths_cycles_and_counts_are_errors() {
    let mut prefix = [0; 12];
    prefix[5] = 1;
    for qname in [
        &[0xc0, 12][..],
        &[0xc0, 13],
        &[1, b'a', 0xc0, 12],
        &[0xc0, 0],
        &[64],
        &[128],
        &[255, 255],
    ] {
        let q = [&prefix[..], qname, &[0, 1, 0, 1]].concat();
        assert!(Question::single(&q).is_err());
        assert!(Message::parse(&q).is_err());
    }
    let mut raw = Message::query(123, Question::new(name("example"), rr::TXT))
        .encode()
        .unwrap();
    raw[7] = 1;
    raw.extend_from_slice(&[192, 12, 0, 16, 0, 1, 0, 0, 0, 0, 0, 2, 2, 99]);
    assert!(Message::parse(&raw).is_err());
    assert_eq!(Question::single(&raw).unwrap().0.name, name("example"));
    for size in [0, 1, 3, 255] {
        raw[36] = size;
        assert!(Message::parse(&raw).is_err());
    }
    assert!(Message::parse(&[255; 12]).is_err());
}
#[test]
fn nsec_type_windows_and_unrecognized_layouts() {
    let n = name("host.local");
    let types = [rr::AAAA, rr::A, rr::A, 255, 256, 777, 65535];
    let ns = Nsec::new(n.clone(), &types).unwrap();
    for k in [0, 1, 2, 27, 28, 29, 47, 254, 255, 256, 257, 777, 778, 65535] {
        assert_eq!(ns.contains(k), types.contains(&k), "{k}")
    }
    let mut m = Message {
        flags: QR | AA,
        answers: vec![Record::new(n.clone(), 120, Data::Nsec(ns))],
        ..Default::default()
    };
    assert_eq!(Message::parse(&m.encode().unwrap()).unwrap(), m);
    m.answers
        .push(Record::new(n, 120, Data::A([192, 0, 2, 1].into())));
    for bad in [
        &[0, 0, 0][..],
        &[0, 0, 1, 0],
        &[0, 0, 1, 2, 0, 1, 4],
        &[0, 0, 33, 1],
        &[0xc0, 12],
    ] {
        m.answers[0].data = Data::Other(rr::NSEC, bad.to_vec());
        assert_eq!(Message::parse(&m.encode().unwrap()).unwrap(), m);
    }
}
