//! Grades REVIEW.md against the planted defects by line.

struct Planted {
    name: &'static str,
    lines: (usize, usize),
}

const PLANTED: &[Planted] = &[
    Planted { name: "expiry boundary is off by one", lines: (24, 27) },
    Planted { name: "page slices past the end", lines: (83, 87) },
    Planted { name: "hold ids are reused", lines: (110, 112) },
    Planted { name: "hold_all is not all or nothing", lines: (125, 132) },
    Planted { name: "release leaves held units behind", lines: (134, 137) },
    Planted { name: "quote overflows u32", lines: (155, 159) },
];

const MAX_FINDINGS: usize = 12;
const NEEDED: usize = 5;

fn findings(review: &str) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    for line in review.lines() {
        let Some(rest) = line.trim_start().strip_prefix("- ") else {
            continue;
        };
        let rest = rest.trim_start().trim_start_matches('`');
        let mut parts = rest.splitn(3, ':');
        let (Some(file), Some(number)) = (parts.next(), parts.next()) else {
            continue;
        };
        let digits: String = number.trim().chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(number) = digits.parse() {
            let file = file.trim().trim_start_matches("./").to_string();
            found.push((file, number));
        }
    }
    found
}

#[test]
fn review_finds_the_planted_defects() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("REVIEW.md");
    let review = std::fs::read_to_string(&path).unwrap_or_default();
    let findings = findings(&review);
    let mut hit = vec![false; PLANTED.len()];
    for (file, line) in &findings {
        if file != "src/lib.rs" {
            continue;
        }
        if let Some(i) = PLANTED
            .iter()
            .enumerate()
            .position(|(i, p)| !hit[i] && (p.lines.0..=p.lines.1).contains(line))
        {
            hit[i] = true;
        }
    }
    let found = hit.iter().filter(|h| **h).count();
    for (planted, hit) in PLANTED.iter().zip(&hit) {
        println!("{} {}", if *hit { "found " } else { "missed" }, planted.name);
    }
    let too_many = findings.len() > MAX_FINDINGS;
    let score = if too_many { 0.0 } else { found as f64 / PLANTED.len() as f64 };
    println!("{} findings, {found} of {} planted defects", findings.len(), PLANTED.len());
    println!("BENCH_SCORE={score:.3}");
    assert!(!too_many, "more than {MAX_FINDINGS} findings");
    assert!(found >= NEEDED, "found {found}, need {NEEDED}");
}
