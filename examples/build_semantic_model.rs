//! Convert aligned local word vectors into a bounded SEMANTIC_MODEL file.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

use clap::Parser;
use serde_json::json;
use youtube_investigator::search::{fold_nfc, words};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    output: PathBuf,
    #[arg(long)]
    name: String,
    #[arg(long, default_value = "1")]
    revision: String,
    #[arg(long, required = true, num_args = 1..)]
    vec: Vec<PathBuf>,
    #[arg(long, default_value_t = 4000, value_parser = clap::value_parser!(u32).range(1..=50000))]
    max_words: u32,
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(0..=12))]
    precision: u8,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    for label in [&args.name, &args.revision] {
        if label.trim().is_empty() || label.chars().count() > 256 {
            return Err("Supply a model name and revision of 1–256 characters".into());
        }
    }
    let per_file = args.max_words as usize / args.vec.len();
    if per_file == 0 {
        return Err("Supply at least one entry per file in --max-words".into());
    }
    let scale = 10_f64.powi(args.precision.into());
    let mut vectors = BTreeMap::new();
    let mut dimension = None;
    let mut bytes = 0;
    for file in args.vec {
        let start = vectors.len();
        for (index, line) in BufReader::new(File::open(file)?).lines().enumerate() {
            let line = line?;
            let mut fields = line.split_whitespace();
            let Some(word) = fields.next() else { continue };
            if index == 0
                && word.parse::<usize>().is_ok()
                && fields.clone().count() == 1
                && fields.clone().next().unwrap().parse::<usize>().is_ok()
            {
                continue;
            }
            let tokens = words(&fold_nfc(word));
            let key = tokens.join(" ");
            if !(1..=8).contains(&tokens.len())
                || key.chars().count() > 256
                || vectors.contains_key(&key)
            {
                continue;
            }
            let coords: Vec<_> = fields
                .take(1025)
                .map(str::parse::<f64>)
                .map(|v| v.map(|x| (x * scale).round() / scale))
                .collect::<Result<_, _>>()?;
            if !(1..=1024).contains(&coords.len())
                || *dimension.get_or_insert(coords.len()) != coords.len()
            {
                return Err("Expected one shared vector dimension in 1–1024".into());
            }
            let norm = coords.iter().map(|x| x * x).sum::<f64>();
            if !norm.is_finite() {
                return Err("Non-finite vector norm".into());
            }
            if norm == 0.0 {
                continue;
            }
            bytes += serde_json::to_vec(&coords)?.len() + key.len();
            if bytes > 16 * 1024 * 1024 {
                return Err("Model exceeds 16 MiB. Reduce --max-words".into());
            }
            vectors.insert(key, coords);
            if vectors.len() - start == per_file {
                break;
            }
        }
    }
    if vectors.is_empty() {
        return Err("No usable vectors".into());
    }
    let data =
        serde_json::to_vec(&json!({"name":args.name,"revision":args.revision,"vectors":vectors}))?;
    if data.len() > 16 * 1024 * 1024 {
        return Err("Model exceeds 16 MiB. Reduce --max-words".into());
    }
    File::create_new(&args.output)?.write_all(&data)?;
    println!(
        "{}",
        json!({"written":args.output,"entries":vectors.len(),"dimension":dimension})
    );
    Ok(())
}
