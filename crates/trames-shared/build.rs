// SPDX-License-Identifier: GPL-3.0-or-later
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    println!("cargo:rerun-if-changed=build.rs");
    let seconds = match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(value) => value.parse().expect("invalid SOURCE_DATE_EPOCH"),
        Err(_) => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    };
    // Linux UTS_VERSION uses an English weekday and month regardless of the
    // build host's locale. Keep calendar conversion out of the guest binary.
    assert!(seconds < 253_402_300_800, "build date exceeds year 9999");
    let mut days = seconds / 86400;
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][(days % 7) as usize];
    let mut year = 1970;
    let leap = loop {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let length = 365 + u64::from(leap);
        if days < length {
            break leap;
        }
        days -= length;
        year += 1;
    };
    let lengths = [
        31,
        28 + u64::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 0;
    while days >= lengths[month] {
        days -= lengths[month];
        month += 1;
    }
    let name = &"JanFebMarAprMayJunJulAugSepOctNovDec"[3 * month..3 * month + 3];
    println!(
        "cargo:rustc-env=TRAMES_UTS_VERSION=#1 Trames {weekday} {name} {:2} {:02}:{:02}:{:02} UTC {year}",
        days + 1,
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    );
}
