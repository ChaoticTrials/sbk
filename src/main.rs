use std::path::{Path, PathBuf};
use std::process;
use std::time::Instant;

use clap::Parser;

use sbk::cli::{Cli, Commands};
use sbk::error::SbkError;
use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::Algorithm;

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {:#}", e);
        process::exit(1);
    }
}

/// Whether `path` names the same open file as this process's standard output
/// (`/dev/stdout`, `/dev/fd/1`, `/proc/self/fd/1`, or any other path to it).
#[cfg(unix)]
fn is_standard_output(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let (Ok(target), Ok(stdout)) = (std::fs::metadata(path), std::fs::metadata("/dev/stdout"))
    else {
        return false;
    };
    target.dev() == stdout.dev() && target.ino() == stdout.ino()
}

#[cfg(not(unix))]
fn is_standard_output(_path: &Path) -> bool {
    false
}

/// Print the conversion summary. When the archive itself is written to
/// standard output the summary goes to standard error, so the stream carries
/// only the archive bytes.
fn report_converted(files: u64, output: &Path, secs: f64) {
    let message = format!(
        "Converted {} file(s) -> {} in {:.2}s.",
        files,
        output.display(),
        secs
    );
    if is_standard_output(output) {
        eprintln!("{message}");
    } else {
        println!("{message}");
    }
}

/// Default archive path `<world name>.sbk` in the current directory.
///
/// The name comes from the canonical world path, so `.` and `..` yield the
/// name of the directory they refer to instead of an empty name. A path with
/// no final component (the filesystem root) falls back to `world`.
fn default_archive_path(world_dir: &Path) -> PathBuf {
    let name = world_dir
        .canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .or_else(|| {
            world_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "world".to_string());
    PathBuf::from(format!("{name}.sbk"))
}

fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Compress {
            world_dir,
            output,
            threads,
            level,
            max_age,
            since,
            exclude,
            include,
            include_session_lock,
            quiet,
            algorithm: algorithm_str,
        } => {
            // Validation
            if let Some(age) = max_age
                && age == 0
            {
                return Err(SbkError::InvalidMaxAge.into());
            }
            if let Some(ts) = since
                && ts < 0
            {
                return Err(SbkError::InvalidSinceTimestamp.into());
            }
            if !exclude.is_empty() && !include.is_empty() {
                return Err(SbkError::ConflictingFilters.into());
            }

            // Validate world_dir
            if !world_dir.exists() || !world_dir.is_dir() {
                return Err(anyhow::anyhow!(
                    "world_dir '{}' does not exist or is not a directory",
                    world_dir.display()
                ));
            }

            // Parse algorithm
            let algorithm = match algorithm_str.to_lowercase().as_str() {
                "lzma2" => Algorithm::Lzma2,
                "zstd" => Algorithm::Zstd,
                other => {
                    eprintln!("error: {}", SbkError::InvalidAlgorithm(other.to_string()));
                    eprintln!("Valid values: lzma2, zstd");
                    std::process::exit(1);
                }
            };

            // Build FilterMode
            let patterns = if !exclude.is_empty() {
                let pats = exclude
                    .iter()
                    .map(|s| {
                        glob::Pattern::new(s).map_err(|e| SbkError::InvalidPattern {
                            pattern: s.clone(),
                            source: e,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                FilterMode::Exclude(pats)
            } else if !include.is_empty() {
                let pats = include
                    .iter()
                    .map(|s| {
                        glob::Pattern::new(s).map_err(|e| SbkError::InvalidPattern {
                            pattern: s.clone(),
                            source: e,
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                FilterMode::Include(pats)
            } else {
                FilterMode::None
            };

            // Determine output path
            let output = output.unwrap_or_else(|| default_archive_path(&world_dir));

            let opts = CompressOptions {
                output,
                threads,
                level,
                algorithm,
                max_age,
                since,
                patterns,
                include_session_lock,
                quiet,
            };

            let t = Instant::now();
            sbk::compress::compress(&world_dir, &opts)?;
            if !quiet {
                println!("Done in {:.2}s.", t.elapsed().as_secs_f64());
            }
        }

        Commands::Decompress {
            archive,
            output,
            threads,
            quiet,
        } => {
            let output = output.unwrap_or_else(|| {
                let stem = archive
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                PathBuf::from(stem)
            });
            let t = Instant::now();
            sbk::decompress::decompress_with_quiet(&archive, &output, threads, quiet)?;
            if !quiet {
                println!("Done in {:.2}s.", t.elapsed().as_secs_f64());
            }
        }

        Commands::Extract {
            archive,
            patterns,
            output,
            threads,
            quiet,
        } => {
            let output = output.unwrap_or_else(|| PathBuf::from("."));
            let t = Instant::now();
            let n = sbk::extract::extract_with_quiet(&archive, &patterns, &output, threads, quiet)?;
            if !quiet {
                println!(
                    "Extracted {} file(s) in {:.2}s.",
                    n,
                    t.elapsed().as_secs_f64()
                );
            }
        }

        Commands::Info { archive, list } => {
            sbk::info::info(&archive, list)?;
        }

        Commands::Verify { archive, threads } => {
            let ok = sbk::verify::verify(&archive, threads)?;
            if !ok {
                process::exit(1);
            }
            println!("Archive verified: all checksums match.");
        }

        Commands::Convert {
            archive,
            to,
            output,
            threads,
            level,
            algorithm: algorithm_str,
        } => {
            let detected = sbk::convert::detect_format(&archive).ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot detect format of '{}'; expected .sbk, .zip, .tar.gz, or .tar.xz",
                    archive.display()
                )
            })?;

            match detected {
                // SBK → other format
                sbk::convert::ConvertFormat::Sbk => {
                    let to_str = to.ok_or_else(|| {
                        anyhow::anyhow!(
                            "--to is required when converting from SBK; valid values: zip, tar.gz, tar.xz"
                        )
                    })?;
                    let format = sbk::convert::ConvertFormat::parse(&to_str)
                        .filter(|f| *f != sbk::convert::ConvertFormat::Sbk)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "unknown --to format '{}': expected zip, tar.gz, tar.xz",
                                to_str
                            )
                        })?;
                    let output = output.unwrap_or_else(|| {
                        let stem = archive
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        PathBuf::from(format!("{}{}", stem, format.extension()))
                    });
                    let t = Instant::now();
                    let n =
                        sbk::convert::convert_from_sbk(&archive, &output, format, threads, level)?;
                    report_converted(n, &output, t.elapsed().as_secs_f64());
                }
                // zip/tar.gz/tar.xz → SBK
                from_format => {
                    if let Some(ref to_str) = to
                        && to_str.to_lowercase() != "sbk"
                    {
                        return Err(anyhow::anyhow!(
                            "cannot convert {:?} to '{}': only --to sbk is valid for non-SBK inputs",
                            from_format,
                            to_str
                        ));
                    }
                    let algorithm = match algorithm_str.to_lowercase().as_str() {
                        "lzma2" => Algorithm::Lzma2,
                        "zstd" => Algorithm::Zstd,
                        other => {
                            return Err(anyhow::anyhow!(
                                "unknown algorithm '{}': expected lzma2, zstd",
                                other
                            ));
                        }
                    };
                    let stem = {
                        let name = archive.file_name().unwrap_or_default().to_string_lossy();
                        let ext = match from_format {
                            sbk::convert::ConvertFormat::TarGz => ".tar.gz",
                            sbk::convert::ConvertFormat::TarXz => ".tar.xz",
                            _ => "",
                        };
                        if ext.is_empty() {
                            archive
                                .file_stem()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string()
                        } else {
                            name.trim_end_matches(ext).to_string()
                        }
                    };
                    let output = output.unwrap_or_else(|| PathBuf::from(format!("{}.sbk", stem)));
                    let t = Instant::now();
                    let n = sbk::convert::convert_to_sbk(
                        &archive,
                        &output,
                        from_format,
                        threads,
                        level,
                        algorithm,
                    )?;
                    report_converted(n, &output, t.elapsed().as_secs_f64());
                }
            }
        }
    }

    Ok(())
}
