//! The light mode (AW_LIGHT=on), in a process of its own: the settings are read once.
use aw_engine::{cpushare, producer::cfg, songs};

#[test]
fn light_mode_saves_work_and_not_bits() {
    std::env::set_var("AW_LIGHT", " On ");
    std::env::set_var("AW_CPU_LIMIT", "0");
    // the light mode is one switch: a quality that is set for the normal mode may stay where it is
    std::env::set_var("AW_QUALITY", "max");
    for k in ["AW_BITRATE", "AW_COMPLEXITY", "AW_SONG_CACHE_MB", "AW_FRAME_MS"] { std::env::remove_var(k); }
    assert!(cpushare::light() && cpushare::thrifty() && !cpushare::small(), "a big host stays one: nothing is slowed down");
    assert_eq!((cfg().bitrate, cfg().complexity, cfg().hurried_bitrate), (192_000, 0, 128_000));
    assert!(songs::on());
}
