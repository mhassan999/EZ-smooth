// Every shader the app uses, compiled at build time (build.rs) and embedded in the exe.
// Shared by build.rs and the app (include!), so the two lists can't drift apart.
// (name, file, entry point, target, defines)

pub const VARIANTS: &[(&str, &str, &str, &str, &[(&str, &str)])] = &[
    ("prep0", "rife.hlsl", "prep", "cs_5_0", &[("PREP", "1"), ("FIRST_BLOCK", "1")]),
    ("prep", "rife.hlsl", "prep", "cs_5_0", &[("PREP", "1"), ("FIRST_BLOCK", "0")]),
    ("conv_s2", "rife.hlsl", "conv", "cs_5_0", &[("CONV", "1"), ("STRIDE", "2"), ("RES", "0"), ("OCT", "4")]),
    ("conv_r4", "rife.hlsl", "conv", "cs_5_0", &[("CONV", "1"), ("STRIDE", "1"), ("RES", "1"), ("OCT", "4")]),
    ("conv_r2", "rife.hlsl", "conv", "cs_5_0", &[("CONV", "1"), ("STRIDE", "1"), ("RES", "1"), ("OCT", "2")]),
    ("conv_r1", "rife.hlsl", "conv", "cs_5_0", &[("CONV", "1"), ("STRIDE", "1"), ("RES", "1"), ("OCT", "1")]),
    ("deconv5", "rife.hlsl", "deconv", "cs_5_0", &[("DECONV", "1"), ("PL", "5")]),
    ("deconv1", "rife.hlsl", "deconv", "cs_5_0", &[("DECONV", "1"), ("PL", "1")]),
    ("head", "rife.hlsl", "head", "cs_5_0", &[("HEAD", "1")]),
    ("stats", "rife.hlsl", "stats", "cs_5_0", &[("STATS", "1")]),
    ("analyze", "rife.hlsl", "analyze", "cs_5_0", &[("ANALYZE", "1")]),
    ("vs_full", "rife.hlsl", "vs_full", "vs_5_0", &[("FINAL", "1")]),
    ("ps_final", "rife.hlsl", "ps_final", "ps_5_0", &[("FINAL", "1")]),
    ("vs_test", "testplayer.hlsl", "vs_full", "vs_5_0", &[]),
    ("ps_test", "testplayer.hlsl", "ps_test", "ps_5_0", &[]),
];
