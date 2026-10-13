//! Independent acceptance programs for the Windows graphics/video libraries.
#![cfg(windows)]

pub mod fixture;
pub mod presenter;
pub mod synthetic;

use anyhow::{Context, Result, bail};
use anyremote_windows_video::{DecoderBackend, DecoderOptions, EncoderBackend, EncoderOptions};
use serde_json::Value;
use std::{fs::OpenOptions, io::Write, path::PathBuf};

/// Deliberately small command line shared by both acceptance programs.
pub struct Arguments {
    pub software: bool,
    pub output: Option<PathBuf>,
}

impl Arguments {
    pub fn parse() -> Result<Self> {
        let mut result = Self {
            software: false,
            output: None,
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--software" => result.software = true,
                "--out" => {
                    result.output = Some(
                        args.next()
                            .context("--out requires a new JSON path")?
                            .into(),
                    )
                }
                _ => bail!("usage: [--software] [--out NEW_REPORT.json]"),
            }
        }
        Ok(result)
    }

    pub fn encoder_options(&self) -> EncoderOptions {
        EncoderOptions {
            backend: if self.software {
                EncoderBackend::Software
            } else {
                EncoderBackend::Hardware
            },
            qp: Some(18),
            ..Default::default()
        }
    }

    pub fn decoder_options(&self) -> DecoderOptions {
        DecoderOptions {
            backend: if self.software {
                DecoderBackend::Software
            } else {
                DecoderBackend::D3d11
            },
            ..Default::default()
        }
    }

    pub fn report(&self, value: &Value) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(value)?;
        if let Some(path) = &self.output {
            OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)?
                .write_all(&bytes)?;
        }
        println!("{}", String::from_utf8(bytes)?);
        Ok(())
    }
}
