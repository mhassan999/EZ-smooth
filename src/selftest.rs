//! Command-line checks of the engine pieces (used during development and for support).
//!
//! `--rife <a.bgra> <b.bgra> <w> <h> <out.bgra> [--half] [--bench N] [--gpu NAME]`
//!   interpolates the midpoint of two raw BGRA frames; with --bench, times every pass.

use crate::gpu::{Gpu, Timer};
use crate::rife::{Rife, Shaders, Weights};
use std::time::Instant;

pub type R<T> = std::result::Result<T, String>;

pub fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

pub fn rife(args: &[String]) -> R<()> {
    let mut pos = Vec::new();
    let (mut half, mut bench, mut gpu) = (false, 0usize, None);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--half" => half = true,
            "--bench" => {
                i += 1;
                bench = args.get(i).and_then(|s| s.parse().ok()).ok_or("--bench needs a count")?;
            }
            "--gpu" => {
                i += 1;
                gpu = args.get(i).cloned();
            }
            s => pos.push(s.to_string()),
        }
        i += 1;
    }
    if pos.len() != 5 {
        return Err("usage: --rife <a.bgra> <b.bgra> <width> <height> <out.bgra> [--half] [--bench N] [--gpu NAME]".into());
    }
    let w: u32 = pos[2].parse().map_err(err)?;
    let h: u32 = pos[3].parse().map_err(err)?;
    let a = std::fs::read(&pos[0]).map_err(err)?;
    let b = std::fs::read(&pos[1]).map_err(err)?;
    let n = (w * h * 4) as usize;
    if a.len() != n || b.len() != n {
        return Err(format!("inputs must be {w}x{h} BGRA ({n} bytes)"));
    }

    let g = Gpu::new(gpu.as_deref()).map_err(err)?;
    println!("gpu: {}", g.name);
    let t = Instant::now();
    let sh = Shaders::new(&g).map_err(err)?;
    println!("shaders: {:.0} ms", ms(t));
    let t = Instant::now();
    let wt = Weights::new(&g).map_err(err)?;
    let net = Rife::new(&g, &sh, &wt, w, h, half).map_err(err)?;
    println!("weights + buffers: {:.0} ms ({}x{} padded, {} passes, {} scale)", ms(t), net.fw, net.fh, net.pass_count(), if half { "half" } else { "full" });

    let ta = g.texture(w, h, Some(&a)).map_err(err)?;
    let tb = g.texture(w, h, Some(&b)).map_err(err)?;
    let to = g.texture(w, h, None).map_err(err)?;
    let (sa, sb, rt) = (g.srv(&ta).map_err(err)?, g.srv(&tb).map_err(err)?, g.rtv(&to).map_err(err)?);
    let t = Instant::now();
    net.encode(&g, &sh, 0..net.pass_count(), &sa, &sb, &rt);
    net.copy_stats(&g);
    let px = g.read_texture(&to).map_err(err)?;
    println!("first frame: {:.1} ms (includes driver warm-up)", ms(t));
    std::fs::write(&pos[4], &px).map_err(err)?;
    if let Some(s) = net.read_stats(&g, true) {
        println!("warp disagreement: {s:.5}");
    }

    if bench > 0 {
        // Warm up until the GPU clocks settle, then throughput: frames back to back, as the
        // live engine issues them; median of 7 rounds.
        let t = Instant::now();
        while t.elapsed().as_secs_f64() < 1.5 {
            net.encode(&g, &sh, 0..net.pass_count(), &sa, &sb, &rt);
            g.wait().map_err(err)?;
        }
        let mut rounds = Vec::new();
        for _ in 0..7 {
            let t = Instant::now();
            for _ in 0..bench {
                net.encode(&g, &sh, 0..net.pass_count(), &sa, &sb, &rt);
            }
            g.wait().map_err(err)?;
            rounds.push(ms(t) / bench as f64);
        }
        rounds.sort_by(|a, b| a.total_cmp(b));
        let per = rounds[3];
        println!("throughput: {per:.2} ms per frame ({:.0} fps), best {:.2}, worst {:.2}", 1000.0 / per, rounds[0], rounds[6]);

        // Per pass, from GPU timestamps.
        let mut timer = Timer::new(&g).map_err(err)?;
        let mut sums = vec![0f64; net.pass_count()];
        for _ in 0..bench {
            timer.begin(&g);
            timer.mark(&g, "start");
            for p in 0..net.pass_count() {
                net.encode(&g, &sh, p..p + 1, &sa, &sb, &rt);
                timer.mark(&g, net.pass_name(p));
            }
            for (p, (_, t)) in timer.end(&g).iter().enumerate() {
                sums[p] += t;
            }
        }
        let mut groups: Vec<(String, f64)> = Vec::new();
        for (p, s) in sums.iter().enumerate() {
            let name = net.pass_name(p);
            let kind = name.split(' ').next_back().unwrap_or(name).trim_end_matches(char::is_numeric).to_string();
            match groups.iter_mut().find(|(k, _)| *k == kind) {
                Some(g) => g.1 += s,
                None => groups.push((kind, *s)),
            }
        }
        let total: f64 = sums.iter().sum::<f64>() / bench as f64;
        println!("per pass (mean of {bench}), total {total:.2} ms:");
        for p in 0..net.pass_count() {
            println!("  {:<14} {:>7.3} ms", net.pass_name(p), sums[p] / bench as f64);
        }
        println!("by kind:");
        for (k, s) in groups {
            println!("  {:<8} {:>7.3} ms ({:.0}%)", k, s / bench as f64, s / bench as f64 / total * 100.0);
        }
    }
    Ok(())
}
