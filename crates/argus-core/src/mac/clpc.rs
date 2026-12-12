//! The processor's own energy counters on macOS 27, where the `Energy Model`
//! ones often stand still: aggregate reports of the AppleCLPC driver that
//! IOReport does not list, so their IDs have to be known.
//!
//! The IDs and how to ask for them are taken from macmon
//! (github.com/vladkens/macmon, `src/clpc.rs` and `src/sources.rs`), which
//! generates them from the drivers of macOS 27.2:
//!
//! MIT License
//!
//! Copyright (c) 2024 vladkens
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.

use super::ioreport::Domain;

/// A driver's counters: the processor cores, the graphics cores, the memory
/// and the whole package.
struct Counters {
    /// Without the `com.apple.driver.Apple` every driver's name starts with.
    driver: &'static str,
    cores: u32,
    graphics: u32,
    memory: u32,
    package: u32,
}

#[rustfmt::skip]
const COUNTERS: [Counters; 17] = [
    Counters { driver: "T6000CLPCv3", cores: 0x4747_9059, graphics: 0x4519_bf1e, memory: 0xd6ca_0cfb, package: 0x3c7a_f4b5 },
    Counters { driver: "T6002CLPC", cores: 0xb501_816b, graphics: 0x9e2c_3e8b, memory: 0x7670_4b08, package: 0xe16c_1380 },
    Counters { driver: "T6020CLPC", cores: 0xe301_cd75, graphics: 0x8f34_cc7a, memory: 0x2624_4bb6, package: 0x9877_104c },
    Counters { driver: "T6022CLPC", cores: 0x76f5_fd21, graphics: 0x9062_4499, memory: 0xe8f2_ddf9, package: 0xef56_ddf3 },
    Counters { driver: "T6030CLPC", cores: 0xbe03_a01a, graphics: 0x472d_6c9c, memory: 0x2380_9c0f, package: 0xd9ac_8450 },
    Counters { driver: "T6031CLPC", cores: 0xd81e_0084, graphics: 0x1085_f98b, memory: 0x65ff_699d, package: 0xfc3f_ce99 },
    Counters { driver: "T6032CLPC", cores: 0xf4a2_1308, graphics: 0x85e8_0513, memory: 0x63dc_aae5, package: 0xfaa8_ecc3 },
    Counters { driver: "T6041CLPC", cores: 0x263c_f1f0, graphics: 0x22e4_cf59, memory: 0xfe93_2624, package: 0xf708_48a3 },
    Counters { driver: "T6050CLPC", cores: 0xd3ab_60bb, graphics: 0x27cd_4ce5, memory: 0xf3c8_1737, package: 0x958c_fda5 },
    Counters { driver: "T6050dCLPC", cores: 0x18b3_010e, graphics: 0xedec_a11a, memory: 0xa331_96f9, package: 0x9ee7_9a95 },
    Counters { driver: "T8103CLPCv3", cores: 0x2cdd_31f2, graphics: 0x21be_cf42, memory: 0xc0c2_0839, package: 0xd685_8d06 },
    Counters { driver: "T8112CLPC", cores: 0xb543_5137, graphics: 0x638d_9d52, memory: 0x8b6e_0faa, package: 0x824b_cad4 },
    Counters { driver: "T8122CLPC", cores: 0x54b5_1c99, graphics: 0xce2d_d9dc, memory: 0x0b96_41d3, package: 0x9709_cb31 },
    Counters { driver: "T8132CLPC", cores: 0x4a85_4d94, graphics: 0x3b3e_3b79, memory: 0x9a44_d225, package: 0x6ab9_90d0 },
    Counters { driver: "T8140CLPC", cores: 0x9bf5_4436, graphics: 0xef70_589c, memory: 0x035f_5005, package: 0x7f14_616c },
    Counters { driver: "T8142CLPC", cores: 0x4370_8744, graphics: 0x6a01_0933, memory: 0xe136_33aa, package: 0xa65a_b9a8 },
    Counters { driver: "T8152CLPC", cores: 0x485d_4bfc, graphics: 0x1178_4654, memory: 0xe17c_13bf, package: 0xf6ed_063b },
];

/// The reports a driver has on this version of macOS, with what each counts,
/// in nanojoules. None for another version or an unknown driver.
pub(super) fn reports(driver: &str, macos: &str) -> Option<[(u64, Domain); 4]> {
    if macos.split('.').next() != Some("27") {
        return None;
    }
    let driver = driver.strip_prefix("com.apple.driver.Apple")?;
    let counters = COUNTERS.iter().find(|row| row.driver == driver)?;
    // The upper half is the report's place in the driver's table.
    let id = |index: u64, key: u32| (index << 32) | u64::from(key);
    Some([
        (id(16, counters.cores), Domain::Cores),
        (id(25, counters.graphics), Domain::Graphics),
        (id(26, counters.memory), Domain::Memory),
        (id(9, counters.package), Domain::Package),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_ids_match_macmons_test_vectors() {
        let m2 = reports("com.apple.driver.AppleT8112CLPC", "27.2.1").unwrap();
        assert_eq!(m2[0], (0x0000_0010_b543_5137, Domain::Cores));
        assert_eq!(m2[1], (0x0000_0019_638d_9d52, Domain::Graphics));
        let m4 = reports("com.apple.driver.AppleT8132CLPC", "27.0").unwrap();
        assert_eq!(m4[0], (0x0000_0010_4a85_4d94, Domain::Cores));
        assert_eq!(m4[3], (0x0000_0009_6ab9_90d0, Domain::Package));
    }

    #[test]
    fn unknown_systems_have_no_reports() {
        assert!(reports("com.apple.driver.AppleT8132CLPC", "26.6.2").is_none());
        assert!(reports("com.apple.driver.AppleT9999CLPC", "27.2").is_none());
    }
}
