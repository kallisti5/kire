#![allow(dead_code)]

mod auth;
mod build;
mod commands;
mod container;
mod jail;
mod layer;
mod oci;
mod reference;
mod registry;
mod rootfs;
mod runtime;
mod store;
mod util;
mod vm;
mod vmbuild;
mod vmrun;
mod vmvol;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

use crate::commands::RunCommand;
use crate::store::Store;

#[derive(Parser, Debug)]
#[command(
    name = "kire",
    version,
    about = "A podman/docker-like container engine for Haiku (native chroot)",
    disable_help_subcommand = true
)]
struct Cli {
    /// Override the data root (also KIRE_ROOT)
    #[arg(long, global = true)]
    root: Option<PathBuf>,
    /// Control filtered /dev mounts (also KIRE_DEV_FILTER)
    #[arg(long, global = true, value_enum, value_name = "MODE")]
    dev_filter: Option<DevFilterArg>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DevFilterArg {
    Auto,
    On,
    Off,
}

#[derive(Args, Debug, Clone)]
struct RunArgs {
    /// Run the container in the background
    #[arg(short = 'd', long)]
    detach: bool,
    /// Assign a name
    #[arg(long)]
    name: Option<String>,
    /// Remove the container when it exits
    #[arg(long = "rm")]
    rm: bool,
    /// Set an environment variable (KEY=VALUE)
    #[arg(short = 'e', long = "env")]
    env: Vec<String>,
    /// Read environment variables from a file
    #[arg(long = "env-file")]
    env_file: Vec<PathBuf>,
    /// Working directory inside the container
    #[arg(short = 'w', long = "workdir")]
    workdir: Option<String>,
    /// Run as uid[:gid]
    #[arg(short = 'u', long = "user")]
    user: Option<String>,
    /// Override the image entrypoint
    #[arg(long = "entrypoint")]
    entrypoint: Option<String>,
    /// Bind-mount a host directory (HOST:CONTAINER[:ro])
    #[arg(short = 'v', long = "volume")]
    volume: Vec<String>,
    /// Allow running a non-Haiku, non-Linux image (will almost certainly fail)
    #[arg(long)]
    allow_foreign: bool,
    /// Keep stdin open and connect it to the container
    #[arg(short = 'i', long)]
    interactive: bool,
    /// Allocate a terminal (Linux images)
    #[arg(short = 't', long)]
    tty: bool,
    /// Publish a port, [IP:]HOST:CONTAINER[/tcp|udp] (Linux images)
    #[arg(short = 'p', long = "publish")]
    publish: Vec<String>,
    /// Network: user (default) or none (Linux images)
    #[arg(long)]
    network: Option<String>,
    /// VM memory, e.g. 512m or 2g (Linux images; default 512m)
    #[arg(short = 'm', long)]
    memory: Option<String>,
    /// VM CPUs (Linux images; default 2)
    #[arg(long)]
    cpus: Option<u32>,
    /// Image reference
    image: String,
    /// Command and arguments
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Build a Haiku base image from the host's .hpkg files
    Bootstrap {
        #[arg(long, default_value = "haiku:latest")]
        tag: String,
        #[arg(long, default_value = "/boot/system/packages")]
        package_dir: PathBuf,
        /// Additional package glob(s), e.g. --package git-*
        #[arg(long = "package")]
        packages: Vec<String>,
        #[arg(short, long)]
        verbose: bool,
    },
    /// Pull an OCI/Docker image from a registry
    Pull {
        #[arg(long)]
        platform: Option<String>,
        /// Registry username (overrides stored credentials)
        #[arg(short = 'u', long)]
        username: Option<String>,
        /// Registry password (overrides stored credentials)
        #[arg(short = 'p', long)]
        password: Option<String>,
        #[arg(long = "no-tls-verify")]
        insecure: bool,
        image: String,
    },
    /// Push an image to an OCI/Docker registry
    Push {
        /// Registry username (overrides stored credentials)
        #[arg(short = 'u', long)]
        username: Option<String>,
        /// Registry password (overrides stored credentials)
        #[arg(short = 'p', long)]
        password: Option<String>,
        #[arg(long = "no-tls-verify")]
        insecure: bool,
        image: String,
    },
    /// Log in to a container registry
    Login {
        /// Registry username
        #[arg(short = 'u', long)]
        username: Option<String>,
        /// Registry password (prefer --password-stdin)
        #[arg(short = 'p', long, conflicts_with = "password_stdin")]
        password: Option<String>,
        /// Read the password from stdin
        #[arg(long = "password-stdin")]
        password_stdin: bool,
        /// Print the stored username for the registry and exit
        #[arg(long = "get-login")]
        get_login: bool,
        /// Skip TLS certificate verification
        #[arg(long = "no-tls-verify")]
        insecure: bool,
        registry: String,
    },
    /// Log out from a container registry
    Logout { registry: String },
    /// List local images
    Images {
        #[arg(short, long)]
        quiet: bool,
    },
    /// Remove one or more images
    Rmi {
        #[arg(short, long)]
        force: bool,
        images: Vec<String>,
    },
    /// Add a tag to an image
    Tag { source: String, target: String },
    /// Create and start a container
    Run(RunArgs),
    /// Create a container without starting it
    Create(RunArgs),
    /// Start one or more containers
    Start { containers: Vec<String> },
    /// Stop one or more containers
    Stop {
        #[arg(short = 't', long, default_value = "10")]
        timeout: u64,
        containers: Vec<String>,
    },
    /// Restart one or more containers
    Restart {
        #[arg(short = 't', long, default_value = "10")]
        timeout: u64,
        containers: Vec<String>,
    },
    /// List containers
    Ps {
        #[arg(short = 'a', long)]
        all: bool,
        #[arg(short, long)]
        quiet: bool,
    },
    /// Remove one or more containers
    Rm {
        #[arg(short, long)]
        force: bool,
        containers: Vec<String>,
    },
    /// Execute a command in a running container
    Exec {
        /// Keep stdin open (Linux containers)
        #[arg(short = 'i', long)]
        interactive: bool,
        /// Allocate a terminal (Linux containers)
        #[arg(short = 't', long)]
        tty: bool,
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        #[arg(short = 'w', long = "workdir")]
        workdir: Option<String>,
        #[arg(short = 'u', long = "user")]
        user: Option<String>,
        container: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Show container logs
    Logs {
        #[arg(short, long)]
        follow: bool,
        container: String,
    },
    /// Inspect a container or image (JSON)
    Inspect { targets: Vec<String> },
    /// Build an image from a Containerfile or Dockerfile
    Build {
        #[arg(short = 't', long)]
        tag: Option<String>,
        /// Path to a Containerfile/Dockerfile (default: Containerfile, then Dockerfile)
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        #[arg(long = "build-arg")]
        build_arg: Vec<String>,
        #[arg(long = "no-pull")]
        no_pull: bool,
        context: PathBuf,
    },
    /// Import a rootfs tar as an image
    Import {
        #[arg(short = 't', long)]
        tag: Option<String>,
        file: PathBuf,
        /// Optional image reference (required unless --tag is used)
        reference: Option<String>,
    },
    /// Export an image's root filesystem as a tar
    Export {
        #[arg(short, long)]
        gzip: bool,
        reference: String,
        file: PathBuf,
    },
    /// Save an image as an OCI layout tar
    Save {
        #[arg(short = 'o', long)]
        output: PathBuf,
        reference: String,
    },
    /// Load an image from an OCI layout tar
    Load {
        #[arg(short = 'i', long)]
        input: PathBuf,
        #[arg(short = 't', long)]
        tag: Option<String>,
    },
    /// Show engine information
    Info,
    /// Manage the VM kit and disks used for Linux images
    #[command(subcommand)]
    Vm(VmCommand),
    /// Show the version
    Version,
    /// Internal: container supervisor
    #[command(name = "__supervise", hide = true)]
    Supervise { id: String },
}

#[derive(Subcommand, Debug)]
enum VmCommand {
    /// Download and verify the VM kit (kernel and initramfs)
    Fetch,
    /// Delete cached Linux image disks that no container uses
    Prune,
}

fn main() {
    let cli = Cli::parse();
    if let Some(root) = &cli.root {
        std::env::set_var("KIRE_ROOT", root);
    }
    if let Some(dev_filter) = cli.dev_filter {
        let value = match dev_filter {
            DevFilterArg::Auto => "auto",
            DevFilterArg::On => "on",
            DevFilterArg::Off => "off",
        };
        std::env::set_var("KIRE_DEV_FILTER", value);
    }
    let store = match Store::open() {
        Ok(store) => store,
        Err(err) => {
            eprintln!("kire: {err:#}");
            std::process::exit(1);
        }
    };
    if let Err(err) = store.ensure() {
        eprintln!("kire: {err:#}");
        std::process::exit(1);
    }

    let code = match dispatch(&store, cli.command) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("kire: {err:#}");
            1
        }
    };
    if code != 0 {
        std::process::exit(code);
    }
}

fn dispatch(store: &Store, command: Command) -> Result<i32> {
    match command {
        Command::Bootstrap {
            tag,
            package_dir,
            packages,
            verbose,
        } => {
            commands::bootstrap(store, &tag, &package_dir, &packages, verbose)?;
            Ok(0)
        }
        Command::Pull {
            platform,
            username,
            password,
            insecure,
            image,
        } => {
            commands::pull(
                store,
                &image,
                platform.as_deref(),
                username,
                password,
                insecure,
            )?;
            Ok(0)
        }
        Command::Push {
            username,
            password,
            insecure,
            image,
        } => {
            commands::push(store, &image, username, password, insecure)?;
            Ok(0)
        }
        Command::Login {
            username,
            password,
            password_stdin,
            get_login,
            insecure,
            registry,
        } => {
            commands::login(
                store,
                &registry,
                username,
                password,
                password_stdin,
                get_login,
                insecure,
            )?;
            Ok(0)
        }
        Command::Logout { registry } => {
            commands::logout(&registry)?;
            Ok(0)
        }
        Command::Images { quiet } => {
            commands::images(store, quiet)?;
            Ok(0)
        }
        Command::Rmi { force, images } => {
            commands::rmi(store, &images, force)?;
            Ok(0)
        }
        Command::Tag { source, target } => {
            commands::tag(store, &source, &target)?;
            Ok(0)
        }
        Command::Run(args) => commands::run(store, run_args(args, false)),
        Command::Create(args) => commands::run(store, run_args(args, true)),
        Command::Start { containers } => {
            commands::start(store, &containers)?;
            Ok(0)
        }
        Command::Stop { timeout, containers } => {
            commands::stop(store, &containers, timeout)?;
            Ok(0)
        }
        Command::Restart { timeout, containers } => {
            commands::restart(store, &containers, timeout)?;
            Ok(0)
        }
        Command::Ps { all, quiet } => {
            commands::ps(store, all, quiet)?;
            Ok(0)
        }
        Command::Rm { force, containers } => {
            commands::rm(store, &containers, force)?;
            Ok(0)
        }
        Command::Exec {
            interactive,
            tty,
            env,
            workdir,
            user,
            container,
            command,
        } => commands::exec(
            store,
            &container,
            command,
            env,
            workdir,
            user,
            interactive,
            tty,
        ),
        Command::Logs { follow, container } => {
            commands::logs(store, &container, follow)?;
            Ok(0)
        }
        Command::Inspect { targets } => {
            commands::inspect(store, &targets)?;
            Ok(0)
        }
        Command::Build {
            tag,
            file,
            build_arg,
            no_pull,
            context,
        } => {
            commands::build(store, &context, tag, file, &build_arg, no_pull)?;
            Ok(0)
        }
        Command::Import {
            tag,
            file,
            reference,
        } => {
            let reference = tag
                .or(reference)
                .context("import requires a reference or --tag")?;
            commands::import(store, &file, &reference)?;
            Ok(0)
        }
        Command::Export {
            gzip,
            reference,
            file,
        } => {
            commands::export(store, &reference, &file, gzip)?;
            Ok(0)
        }
        Command::Save { output, reference } => {
            commands::save(store, &reference, &output)?;
            Ok(0)
        }
        Command::Load { input, tag } => {
            commands::load(store, &input, tag)?;
            Ok(0)
        }
        Command::Info => {
            commands::info(store)?;
            Ok(0)
        }
        Command::Vm(VmCommand::Fetch) => {
            commands::vm_fetch(store)?;
            Ok(0)
        }
        Command::Vm(VmCommand::Prune) => {
            commands::vm_prune(store)?;
            Ok(0)
        }
        Command::Version => {
            println!("kire {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Command::Supervise { id } => container::supervise(store, &id),
    }
}

fn run_args(args: RunArgs, create_only: bool) -> RunCommand {
    RunCommand {
        detach: args.detach,
        name: args.name,
        rm: args.rm,
        env: args.env,
        env_files: args.env_file,
        workdir: args.workdir,
        user: args.user,
        entrypoint: args.entrypoint,
        volumes: args.volume,
        allow_foreign: args.allow_foreign,
        vm: vm::VmOptions {
            interactive: args.interactive,
            tty: args.tty,
            publish: args.publish,
            network: args.network,
            memory: args.memory,
            cpus: args.cpus,
        },
        image: args.image,
        command: args.command,
        create_only,
    }
}
