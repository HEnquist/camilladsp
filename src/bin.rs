// CamillaDSP - A flexible tool for processing audio
// Copyright (C) 2026 Henrik Enquist
//
// This file is part of CamillaDSP.
//
// CamillaDSP is free software; you can redistribute it and/or modify it
// under the terms of either:
//
// a) the GNU General Public License version 3,
//    or
// b) the Mozilla Public License Version 2.0.
//
// You should have received copies of the GNU General Public License and the
// Mozilla Public License along with this program. If not, see
// <https://www.gnu.org/licenses/> and <https://www.mozilla.org/MPL/2.0/>.

#[macro_use]
extern crate log;

use clap::{Arg, ArgAction, Command, crate_authors, crate_description, crate_version};
use git_version::git_version;
use std::io::IsTerminal;
use std::net::IpAddr;
use std::path::PathBuf;

use dont_stop_me_now::{Builder, FileOptions, Format, Line, LocalTime, TimeFormat};
use log::{Level, LevelFilter};

use camilladsp::config;
use camilladsp::engine::{EXIT_BAD_CONFIG, EXIT_OK, EngineConfig, run_engine};
use camilladsp::statefile;
use camilladsp::{ProcessingParameters, list_supported_devices};

const GIT_HASH: &str = git_version!(fallback = "unknown");
// Display name. The package name from crate_name!() is the lowercase "camilladsp".
const APP_NAME: &str = "CamillaDSP";

// The format for log files, and for stderr when it is not a terminal:
// `2026-12-16 14:03:27.123456 WARN  [camilladsp::module] <src/module.rs:42> message`
const LOG_FORMAT: Format = Format {
    time: TimeFormat::Local,
    level: true,
    module_path: true,
    location: true,
};

// The same as `LOG_FORMAT`, with the level coloured for a terminal.
fn colored_log_format(w: &mut dyn std::io::Write, line: &Line) -> std::io::Result<()> {
    const RESET: &str = "\x1b[0m";
    // Colours from the 256-colour palette, with info left uncoloured.
    let color = match line.level {
        Level::Error => "\x1b[38;5;196m",
        Level::Warn => "\x1b[38;5;208m",
        Level::Info => "",
        Level::Debug => "\x1b[38;5;27m",
        Level::Trace => "\x1b[38;5;8m",
    };
    write!(
        w,
        "{} {color}{:<5}{RESET} [{}] ",
        LocalTime(line.time),
        line.level,
        line.module_path.unwrap_or("?"),
    )?;
    match (line.file, line.line) {
        (Some(file), Some(nbr)) => write!(w, "<{file}:{nbr}> ")?,
        (Some(file), None) => write!(w, "<{file}> ")?,
        (None, _) => {}
    }
    w.write_all(line.message.as_bytes())?;
    if line.truncated {
        w.write_all(b" [cut off]")?;
    }
    Ok(())
}

// Windows consoles only interpret ANSI colour codes once virtual terminal processing is enabled.
#[cfg(windows)]
fn enable_ansi_colors() {
    use windows::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle,
        STD_ERROR_HANDLE, SetConsoleMode,
    };
    unsafe {
        if let Ok(handle) = GetStdHandle(STD_ERROR_HANDLE) {
            let mut mode = CONSOLE_MODE::default();
            if GetConsoleMode(handle, &mut mode).is_ok() {
                let _ = SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }
}

#[cfg(not(windows))]
fn enable_ansi_colors() {}

// Parses a log specification such as `info, camilladsp::wasapi_backend=trace`.
// The bare level applies to all modules not listed, and is `info` when left out.
fn parse_log_spec(spec: &str) -> Result<(LevelFilter, Vec<(String, LevelFilter)>), String> {
    let invalid = |part: &str| format!("invalid part '{part}'");
    let mut level = LevelFilter::Info;
    let mut modules = Vec::new();
    for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once('=') {
            Some((module, module_level)) => {
                let module_level = module_level.trim().parse().map_err(|_| invalid(part))?;
                modules.push((module.trim().to_string(), module_level));
            }
            None => level = part.parse().map_err(|_| invalid(part))?,
        }
    }
    Ok((level, modules))
}

fn parse_gain_value(v: &str) -> Result<f32, String> {
    if let Ok(gain) = v.parse::<f32>()
        && (-120.0..=20.0).contains(&gain)
    {
        return Ok(gain);
    }
    Err(String::from("Must be a number between -120 and +20"))
}

fn main_process() -> i32 {
    let mut features = Vec::new();
    if cfg!(feature = "secure-websocket") {
        features.push("secure-websocket");
    }
    if cfg!(feature = "debug") {
        features.push("debug");
    }
    let featurelist = if features.is_empty() {
        "Built with features: none".to_string()
    } else {
        format!("Built with features: {}", features.join(", "))
    };

    // The sample precision is a rustc cfg rather than a Cargo feature, so it is
    // reported separately to avoid implying it can be selected with --features.
    let precision = if cfg!(camillafloat_f32) { "f32" } else { "f64" };
    let precision_notice = format!("Sample precision: {precision}");

    let (pb_types, cap_types) = list_supported_devices();
    let playback_types = format!("Playback: {}", pb_types.join(", "));
    let capture_types = format!("Capture: {}", cap_types.join(", "));

    let license_notice = "License: GPLv3 or MPL-2.0".to_string();

    let version_with_hash: &'static str =
        Box::leak(format!("{} ({})", crate_version!(), GIT_HASH).into_boxed_str());

    let longabout = format!(
        "{} v{} ({})\n{}\n{}\n\n{}\n\n{}\n{}\n\nSupported device types:\n{}\n{}",
        APP_NAME,
        crate_version!(),
        GIT_HASH,
        crate_authors!(),
        crate_description!(),
        license_notice,
        featurelist,
        precision_notice,
        capture_types,
        playback_types
    );

    let clapapp = Command::new(APP_NAME)
        .version(version_with_hash)
        .about(longabout)
        .author(crate_authors!())
        //.setting(AppSettings::ArgRequiredElseHelp)
        .arg(
            Arg::new("configfile")
                .help("The configuration file to use")
                .index(1)
                .value_name("CONFIGFILE")
                .action(ArgAction::Set)
                .value_parser(clap::builder::NonEmptyStringValueParser::new())
                .required_unless_present_any(["wait", "statefile"]),
        )
        .arg(
            Arg::new("statefile")
                .help("Use the given file to persist the state")
                .short('s')
                .long("statefile")
                .value_name("STATEFILE")
                .action(ArgAction::Set)
                .display_order(2)
                .value_parser(clap::builder::NonEmptyStringValueParser::new()),
        )
        .arg(
            Arg::new("check")
                .help("Check config file and exit")
                .short('c')
                .long("check")
                .display_order(4)
                .requires("configfile")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("verbosity")
                .help("Increase message verbosity")
                .short('v')
                .display_order(100)
                .action(ArgAction::Count),
        )
        .arg(
            Arg::new("loglevel")
                .help("Set log level")
                .short('l')
                .long("loglevel")
                .value_name("LOGLEVEL")
                .display_order(101)
                .conflicts_with("verbosity")
                .action(ArgAction::Set)
                .value_parser(["trace", "debug", "info", "warn", "error", "off"]),
        )
        .arg(
            Arg::new("logfile")
                .help("Write logs to the given file path")
                .short('o')
                .long("logfile")
                .value_name("LOGFILE")
                .display_order(102)
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("log_rotate_size")
                .help("Rotate log file when the size in bytes exceeds this value")
                .long("log_rotate_size")
                .value_name("ROTATE_SIZE")
                .display_order(103)
                .requires("logfile")
                .value_parser(clap::value_parser!(u32).range(1000..))
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("log_keep_nbr")
                .help("Number of previous log files to keep")
                .long("log_keep_nbr")
                .value_name("KEEP_NBR")
                .display_order(104)
                .requires("log_rotate_size")
                .value_parser(clap::value_parser!(u32))
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("custom_log_spec")
                .help("Custom logger specification")
                .long("custom_log_spec")
                .value_name("LOG_SPEC")
                .display_order(105)
                .value_parser(clap::value_parser!(String))
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("gain")
                .help("Initial gain in dB for main volume control")
                .short('g')
                .long("gain")
                .value_name("GAIN")
                .display_order(300)
                .action(ArgAction::Set)
                .value_parser(parse_gain_value),
        )
        .arg(
            Arg::new("gain1")
                .help("Initial gain in dB for Aux1 fader")
                .long("gain1")
                .value_name("GAIN1")
                .display_order(301)
                .action(ArgAction::Set)
                .value_parser(parse_gain_value),
        )
        .arg(
            Arg::new("gain2")
                .help("Initial gain in dB for Aux2 fader")
                .long("gain2")
                .value_name("GAIN2")
                .display_order(302)
                .action(ArgAction::Set)
                .value_parser(parse_gain_value),
        )
        .arg(
            Arg::new("gain3")
                .help("Initial gain in dB for Aux3 fader")
                .long("gain3")
                .value_name("GAIN3")
                .display_order(303)
                .action(ArgAction::Set)
                .value_parser(parse_gain_value),
        )
        .arg(
            Arg::new("gain4")
                .help("Initial gain in dB for Aux4 fader")
                .long("gain4")
                .value_name("GAIN4")
                .display_order(304)
                .action(ArgAction::Set)
                .value_parser(parse_gain_value),
        )
        .arg(
            Arg::new("mute")
                .help("Start with main volume control muted")
                .short('m')
                .long("mute")
                .display_order(310)
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("mute1")
                .help("Start with Aux1 fader muted")
                .long("mute1")
                .display_order(311)
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("mute2")
                .help("Start with Aux2 fader muted")
                .long("mute2")
                .display_order(312)
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("mute3")
                .help("Start with Aux3 fader muted")
                .long("mute3")
                .display_order(313)
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("mute4")
                .help("Start with Aux4 fader muted")
                .long("mute4")
                .display_order(314)
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("samplerate")
                .help("Override samplerate in config")
                .short('r')
                .long("samplerate")
                .value_name("SAMPLERATE")
                .display_order(400)
                .action(ArgAction::Set)
                .value_parser(clap::builder::RangedU64ValueParser::<usize>::new().range(1..)),
        )
        .arg(
            Arg::new("channels")
                .help("Override number of channels of capture device in config")
                .short('n')
                .long("channels")
                .value_name("CHANNELS")
                .display_order(400)
                .action(ArgAction::Set)
                .value_parser(clap::builder::RangedU64ValueParser::<usize>::new().range(1..)),
        )
        .arg(
            Arg::new("extra_samples")
                .help("Override number of extra samples in config")
                .short('e')
                .long("extra_samples")
                .value_name("EXTRA_SAMPLES")
                .display_order(400)
                .action(ArgAction::Set)
                .value_parser(clap::builder::RangedU64ValueParser::<usize>::new().range(1..)),
        )
        .arg(
            Arg::new("format")
                .short('f')
                .long("format")
                .value_name("FORMAT")
                .display_order(410)
                .action(ArgAction::Set)
                .value_parser([
                    "S16_LE",
                    "S24_3_LE",
                    "S24_4_LJ_LE",
                    "S24_4_RJ_LE",
                    "S32_LE",
                    "F32_LE",
                    "F64_LE",
                ])
                .help("Override sample format of capture device in config"),
        )
        .arg(
            Arg::new("port")
                .help("Port for websocket server")
                .short('p')
                .long("port")
                .value_name("PORT")
                .display_order(200)
                .action(ArgAction::Set)
                .value_parser(clap::builder::RangedU64ValueParser::<usize>::new().range(0..65535)),
        )
        .arg(
            Arg::new("address")
                .help("IP address to bind websocket server to")
                .short('a')
                .long("address")
                .value_name("ADDRESS")
                .display_order(200)
                .action(ArgAction::Set)
                .requires("port")
                .value_parser(|val: &str| -> Result<String, String> {
                    if val.parse::<IpAddr>().is_ok() {
                        return Ok(val.to_string());
                    }
                    Err(String::from("Must be a valid IP address"))
                }),
        )
        .arg(
            Arg::new("wait")
                .short('w')
                .long("wait")
                .display_order(200)
                .help("Wait for config from websocket")
                .requires("port")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new("no_config")
                .long("no_config")
                .display_order(299)
                .help("Ignore config file in statefile and start without")
                .requires("wait")
                .requires("statefile")
                .conflicts_with("configfile")
                .action(ArgAction::SetTrue),
        );
    #[cfg(feature = "secure-websocket")]
    let clapapp = clapapp
        .arg(
            Arg::new("cert")
                .help("Path to .pfx/.p12 certificate file")
                .long("cert")
                .value_name("CERT")
                .display_order(220)
                .action(ArgAction::Set)
                .requires("port"),
        )
        .arg(
            Arg::new("pass")
                .help("Password for .pfx/.p12 certificate file")
                .long("pass")
                .value_name("PASS")
                .display_order(220)
                .action(ArgAction::Set)
                .requires("port"),
        );
    let matches = clapapp.get_matches();

    let mut loglevel = match matches.get_count("verbosity") {
        0 => "info",
        1 => "debug",
        2 => "trace",
        _ => "trace",
    };

    if let Some(level) = matches.get_one::<String>("loglevel") {
        loglevel = level;
    }
    if let Some(spec) = matches.get_one::<String>("custom_log_spec") {
        loglevel = spec;
    }

    let (level, modules) =
        parse_log_spec(loglevel).expect("The provided logger specification is invalid");
    let mut logger = Builder::new(level);
    for (module, module_level) in &modules {
        logger = logger.module_level(module, *module_level);
    }
    if let Some(logfile) = matches.get_one::<String>("logfile") {
        let mut path = PathBuf::from(logfile);
        if !path.is_absolute() {
            let mut fullpath = std::env::current_dir().unwrap();
            fullpath.push(path);
            path = fullpath;
        }
        // With rotation the file is appended to, so the log of the previous run is kept until
        // it is rotated. Without rotation it starts over.
        let mut options = FileOptions::new(path);
        if let Some(rotate_size) = matches.get_one::<u32>("log_rotate_size") {
            options = options.rotate_size(*rotate_size as u64);
            if let Some(keep_nbr) = matches.get_one::<u32>("log_keep_nbr") {
                options = options.keep(*keep_nbr as usize);
            }
        } else {
            options = options.append(false);
        }
        logger = logger.file(options).format(LOG_FORMAT);
    } else if std::io::stderr().is_terminal() {
        enable_ansi_colors();
        logger = logger.format_fn(colored_log_format);
    } else {
        logger = logger.format(LOG_FORMAT);
    }
    // Dropping the handle on return from this function writes out the queued messages.
    let _logger = logger.start().unwrap();
    info!("CamillaDSP version {} ({})", crate_version!(), GIT_HASH);
    info!(
        "Running on {}, {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );

    {
        let mut overrides = config::OVERRIDES.write();
        overrides.samplerate = matches.get_one::<usize>("samplerate").copied();
        overrides.extra_samples = matches.get_one::<usize>("extra_samples").copied();
        overrides.channels = matches.get_one::<usize>("channels").copied();
        overrides.sample_format = matches
            .get_one::<String>("format")
            .map(|s| config::BinarySampleFormat::from_name(s).unwrap());
    }

    let statefilename: Option<String> = matches.get_one::<String>("statefile").cloned();
    let state = if let Some(filename) = &statefilename {
        statefile::load_state(filename)
    } else {
        None
    };
    debug!("Loaded state: {state:?}");

    let mut initial_volumes = if let Some(s) = &state {
        debug!("Using statefile for initial volume");
        s.volumes()
    } else {
        debug!("Using default initial volume");
        [
            ProcessingParameters::DEFAULT_VOLUME,
            ProcessingParameters::DEFAULT_VOLUME,
            ProcessingParameters::DEFAULT_VOLUME,
            ProcessingParameters::DEFAULT_VOLUME,
            ProcessingParameters::DEFAULT_VOLUME,
        ]
    };
    if let Some(v) = matches.get_one::<f32>("gain") {
        debug!("Using command line argument for initial main volume");
        initial_volumes[0] = *v;
    }
    if let Some(v) = matches.get_one::<f32>("gain1") {
        debug!("Using command line argument for initial Aux1 volume");
        initial_volumes[1] = *v;
    }
    if let Some(v) = matches.get_one::<f32>("gain2") {
        debug!("Using command line argument for initial Aux2 volume");
        initial_volumes[2] = *v;
    }
    if let Some(v) = matches.get_one::<f32>("gain3") {
        debug!("Using command line argument for initial Aux3 volume");
        initial_volumes[3] = *v;
    }
    if let Some(v) = matches.get_one::<f32>("gain4") {
        debug!("Using command line argument for initial Aux4 volume");
        initial_volumes[4] = *v;
    }

    let mut initial_mutes = if let Some(s) = &state {
        debug!("Using statefile for initial mute");
        s.mute
    } else {
        debug!("Using default initial mute");
        [
            ProcessingParameters::DEFAULT_MUTE,
            ProcessingParameters::DEFAULT_MUTE,
            ProcessingParameters::DEFAULT_MUTE,
            ProcessingParameters::DEFAULT_MUTE,
            ProcessingParameters::DEFAULT_MUTE,
        ]
    };
    if matches.get_flag("mute") {
        debug!("Using command line argument for initial main mute");
        initial_mutes[0] = true;
    }
    if matches.get_flag("mute1") {
        debug!("Using command line argument for initial Aux1 mute");
        initial_mutes[1] = true;
    }
    if matches.get_flag("mute2") {
        debug!("Using command line argument for initial Aux2 mute");
        initial_mutes[2] = true;
    }
    if matches.get_flag("mute3") {
        debug!("Using command line argument for initial Aux3 mute");
        initial_mutes[3] = true;
    }
    if matches.get_flag("mute4") {
        debug!("Using command line argument for initial Aux4 mute");
        initial_mutes[4] = true;
    }

    debug!("Initial mute: {initial_mutes:?}");
    debug!("Initial volume: {initial_volumes:?}");

    let mut configname = matches.get_one::<String>("configfile").cloned();
    debug!("Read config file {configname:?}");

    if matches.get_flag("check") {
        match config::load_validate_config(&configname.unwrap()) {
            Ok(_) => {
                println!("Config is valid");
                return EXIT_OK;
            }
            Err(err) => {
                println!("Config is not valid");
                println!("{err}");
                return EXIT_BAD_CONFIG;
            }
        }
    }

    if configname.is_none()
        && let Some(s) = &state
    {
        if matches.get_flag("no_config") {
            debug!("Ignoring config from statefile as per command line argument");
        } else {
            debug!("Using config from statefile");
            configname.clone_from(&s.config_path);
        }
    }

    // All state variables are prepared, save to the statefile if needed
    if let Some(fname) = &statefilename {
        match statefile::State::new(configname.clone(), initial_mutes, initial_volumes) {
            Ok(state_to_save) => {
                if state.is_none() || state.map(|s| s != state_to_save).unwrap_or(false) {
                    statefile::save_state_to_file(fname, &state_to_save);
                } else {
                    debug!("No change to state from {fname}, not overwriting.");
                }
            }
            Err(err) => error!("Not saving state to '{fname}', error: {err}"),
        }
    }

    let engine_config = EngineConfig {
        configname,
        statefilename,
        initial_volumes,
        initial_mutes,
        wait: matches.get_flag("wait"),
        ws_port: matches.get_one::<usize>("port").copied(),
        ws_address: matches
            .get_one::<String>("address")
            .cloned()
            .unwrap_or("127.0.0.1".to_string()),
        #[cfg(feature = "secure-websocket")]
        ws_cert: matches.get_one::<String>("cert").cloned(),
        #[cfg(feature = "secure-websocket")]
        ws_pass: matches.get_one::<String>("pass").cloned(),
    };

    run_engine(engine_config)
}

fn main() {
    std::process::exit(main_process());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_spec_with_modules() {
        let (level, modules) =
            parse_log_spec("warn, camilladsp::wasapi_backend=trace , tungstenite=off").unwrap();
        assert_eq!(level, LevelFilter::Warn);
        assert_eq!(
            modules,
            vec![
                ("camilladsp::wasapi_backend".to_string(), LevelFilter::Trace),
                ("tungstenite".to_string(), LevelFilter::Off),
            ]
        );
    }

    #[test]
    fn log_spec_defaults_to_info() {
        let (level, modules) = parse_log_spec("camilladsp::filters=debug").unwrap();
        assert_eq!(level, LevelFilter::Info);
        assert_eq!(modules.len(), 1);
    }

    #[test]
    fn log_spec_rejects_bad_levels() {
        assert!(parse_log_spec("loud").is_err());
        assert!(parse_log_spec("camilladsp::filters=loud").is_err());
        assert!(parse_log_spec("camilladsp::filters").is_err());
    }
}
