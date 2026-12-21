use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use multidrive_core::{AppCatalog, VirtualDisplaySpec};
use multidrive_fleet::{LaneSpec, Manifest};
use multidrive_scrcpy::AdbClient;

#[derive(Args)]
pub struct Run {
    /// Repeat for independent lanes. Put task last if it contains commas.
    #[arg(long, value_name = "device=SERIAL,vd=WxH/dpi,app=APP,task=TEXT")]
    lane: Vec<String>,
    #[arg(long)]
    device: Option<String>,
    #[arg(long, conflicts_with = "lane")]
    virtual_screens: Option<u16>,
    #[arg(long, default_value = "default")]
    vd_size: VirtualDisplaySpec,
    #[arg(long)]
    app: Option<String>,
    #[arg(long)]
    task: Option<String>,
    /// Finish on computer.stop.
    #[arg(long)]
    once: bool,
    /// Maximum active seconds per lane.
    #[arg(long)]
    max_duration: Option<u64>,
    /// Capture Android output audio.
    #[arg(long)]
    audio: bool,
    /// Capture microphone audio.
    #[arg(long, conflicts_with = "audio")]
    mic: bool,
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long)]
    pub json: bool,
}

impl Run {
    fn parse_lane(&self, input: &str) -> Result<LaneSpec> {
        let mut spec = LaneSpec {
            device: self.device.clone().unwrap_or_default(),
            slot: None,
            vd: self.vd_size.clone(),
            app: self.app.clone(),
            task: self.task.clone(),
            once: self.once,
            max_duration: self.max_duration,
            audio: self.audio,
            mic: self.mic,
        };
        let mut remaining = input;
        while !remaining.is_empty() {
            let (key, tail) = remaining
                .split_once('=')
                .context("expected key=value lane spec")?;
            let (value, rest) = tail.split_once(',').unwrap_or((tail, ""));
            let value = value.trim();
            match key.trim() {
                "device" => spec.device = value.into(),
                "slot" => spec.slot = Some(value.into()),
                "vd" => spec.vd = value.parse()?,
                "app" => spec.app = Some(value.into()),
                "task" => {
                    spec.task = Some(tail.into());
                    break;
                }
                "destroy_content" => spec.vd.destroy_content = value.parse()?,
                "system_decorations" => spec.vd.system_decorations = value.parse()?,
                _ => bail!("unknown lane key {key}"),
            }
            remaining = rest;
        }
        if let Some(app) = &spec.app {
            AppCatalog::resolve(app, None)?;
        }
        spec.vd.validate()?;
        Ok(spec)
    }
    pub async fn expand(&self, adb: &AdbClient) -> Result<Manifest> {
        let mut lanes = if self.lane.is_empty() {
            let count = self.virtual_screens.unwrap_or(1);
            ensure!(count > 0, "expected at least one screen");
            vec![self.parse_lane("")?; count.into()]
        } else {
            self.lane
                .iter()
                .map(|s| self.parse_lane(s))
                .collect::<Result<Vec<_>>>()?
        };
        if lanes.iter().any(|s| s.device.is_empty()) {
            let devices = adb.devices().await?;
            ensure!(
                devices.len() == 1,
                "specify a device when there is not exactly one authorized phone"
            );
            for s in &mut lanes {
                if s.device.is_empty() {
                    s.device = devices[0].clone()
                }
            }
        }
        Ok(Manifest { lanes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Command};
    use clap::{CommandFactory, Parser};
    #[test]
    fn clap_contract() {
        Cli::command().debug_assert();
        assert!(
            Cli::try_parse_from(["multidrive", "auth", "login", "--import-codex", "--force"])
                .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "multidrive",
                "run",
                "--lane",
                "vd=default",
                "--virtual-screens",
                "3"
            ])
            .is_err()
        );
    }
    #[tokio::test]
    async fn repeated_specs() {
        let cli = Cli::parse_from([
            "multidrive",
            "run",
            "--device",
            "A",
            "--lane",
            "vd=800x600/240,app=微信,task=Read, then wait",
            "--lane",
            "device=B,slot=display0",
        ]);
        let Command::Run(opts) = cli.command else {
            unreachable!()
        };
        let plan = opts
            .expand(&AdbClient::default())
            .await
            .unwrap()
            .normalize()
            .unwrap();
        assert_eq!(plan[0].0.to_string(), "A#vd0");
        assert_eq!(plan[0].1.task.as_deref(), Some("Read, then wait"));
        assert_eq!(plan[1].0.to_string(), "B#display0");
    }
}
