# Architecture

This is an overview of Hydra's inner workings.
You can use it as a guide to navigate the codebase or ask questions.

## Components

Hydra's components are split across a coordinator machine and any number of builder machines.
The NixOS modules in `nixos-modules/` reflect this split: `web-app`, `notify` and `queue-runner` run on the master, while `builder` runs on remote machines.
The optional `ad-hoc` module also runs on the master.
For small installations, all of them can run on a single host (the `hydra` module combines them).
But most installation will want to use multiple build machines for scale.

### Coordinator machine

These components all share a single Nix store and PostgreSQL database on the master:

- **PostgreSQL database**
    - stores configuration, the build queue (scheduled and finished builds), and results
- **`hydra-server`** (Perl, Catalyst)
    - web frontend and REST API
    - user authentication (built-in or LDAP)
- **`hydra-ws`** (Rust)
    - WebSocket service for streaming live build logs
    - reads build metadata from PostgreSQL and tails log files from the coordinator's store
    - listens for PostgreSQL build-completion notifications and forwards events to clients
- **`hydra-evaluator`** (Rust)
    - periodically evaluates jobsets, running `nix-eval-jobs` itself
    - writes `.drv` files into the coordinator's Nix store
    - adds new builds to the queue when evaluation results change
- **`hydra-fetch-input`** (Perl)
    - fetches one jobset input of a plugin-provided type, on the evaluator's behalf
    - stays Perl because input types are a plugin interface;
      it touches nothing but the plugins' own cache tables
- **`hydra-prepare-declarative-jobset`** (Perl)
    - applies a declarative project's specification before its `.jobsets` jobset is evaluated
- **`hydra-queue-runner`** (Rust)
    - reads `.drv` files from the coordinator's Nix store
    - schedules build steps across builders
    - uploads results to a destination store
    - exposes a gRPC service that builders connect to
- **`hydra-notify`** (Perl)
    - dispatches post-build notifications to plugins (email, GitHub/GitLab status, Slack, etc.)
    - listens for PostgreSQL `NOTIFY` events from the queue runner
- **`hydra-ad-hoc`** (Rust, optional, experimental)
    - serves the nix daemon protocol on a Unix socket, presenting Hydra as one giant nix daemon
    - a `nix-build` or `nix-store --realise` pointed at it has its derivations built by the queue runner and builders instead of locally
    - files such ad hoc jobs under a hidden `adhoc/adhoc` jobset; nothing inside Hydra uses it
    - streams each build step's log back to the waiting client, via `build-logs`
    - see [Ad hoc builds](configuration.md#ad-hoc-builds-optional-experimental)
- **Plugin system** (Perl)
    - input plugins extend the evaluator with new source types (Git, Mercurial, Darcs, etc.)
    - notification plugins react to build lifecycle events
    - which program calls which plugin hooks, and how they find the programs they run, is described under [Inputs](plugins/README.md#inputs)

### Destination store

The queue runner uploads built outputs to a *destination store*, which is separate from the coordinator's local Nix store.
This can be an S3-compatible binary cache, or for small installations it can just be the coordinator's own store.
See [Populating a Cache](configuration.md#populating-a-cache) for configuration.

### Builder machines

Builders have their own Nix store — they do not need access to the coordinator's store or database.

- **`hydra-builder`** (Rust)
    - build execution agent that runs on remote machines
    - connects to the queue runner's gRPC service
    - receives derivations to build, streams back logs and results

## Rust crate dependencies

The following is the [transitive reduction](https://en.wikipedia.org/wiki/Transitive_reduction) of the dependency graph between the Rust crates in this repo.
Solid arrows are normal dependencies; dashed arrows are dev (test-only) dependencies.

<!-- Regenerate with: python3 scripts/dependency-diagram.py --update -->

```mermaid
graph BT
    binary-cache --> daemon-client-utils
    nix-support --> store-path-utils
    db --> nix-support
    hydra-proto --> nix-support
    hydra-ad-hoc --> build-logs
    hydra-ad-hoc --> db
    hydra-ad-hoc --> hydra-tracing
    hydra-evaluator --> daemon-client-utils
    hydra-evaluator --> db
    hydra-evaluator --> hydra-programs
    hydra-evaluator --> hydra-tracing
    hydra-ws --> build-logs
    hydra-ws --> db
    hydra-ws --> hydra-tracing
    store-transfer --> daemon-client-utils
    store-transfer --> hydra-proto
    hydra-builder --> binary-cache
    hydra-builder --> hydra-programs
    hydra-builder --> hydra-tracing
    hydra-builder --> store-transfer
    hydra-queue-runner --> binary-cache
    hydra-queue-runner --> db
    hydra-queue-runner --> hydra-programs
    hydra-queue-runner --> hydra-tracing
    hydra-queue-runner --> store-transfer
    binary-cache -.-> hydra-tracing
    db -.-> test-utils
```

### Shared Rust libraries

- `hydra-proto`:
  generated gRPC/protobuf code for the builder ↔ queue-runner interface (message types, client stubs, server traits)

- `db`:
  PostgreSQL database access via SQLx (models, queries, connection pooling)

- `binary-cache`:
  reading and writing Nix binary cache artifacts (NARinfo, NAR files, signatures, presigned uploads)

- `build-logs`:
  following build-step logs as the queue runner writes them, and reading its step/build notifications; shared by `hydra-ws` and `hydra-ad-hoc`

- `daemon-client-utils`:
  Various utilities for working with the daemon connection beyond what the Harmonia libraries provide.

- `store-transfer`:
  shared import/export logic for streaming store objects as `AddToStoreRequest` protobuf messages, used by both the builder and queue-runner

- `nix-support`:
  Infrastructure for interpreting the `${store_object}/nix-support` directory convention

- `store-path-utils`:
  lightweight store path utilities built on harmonia types

- `tracing`:
  OpenTelemetry/tracing setup with optional gRPC export

- `test-utils`:
  test fixtures and helpers for integration tests

## Source layout

The repository is organized into subprojects, under `subprojects/`.
Meson [subprojects](https://mesonbuild.com/Subprojects.html) are used for most things, such as the Perl, the web application's static files and the manual.
Cargo's notion of a [workspace](https://doc.rust-lang.org/cargo/reference/workspaces.html) plays a similar role to Meson's notion of a project with subprojects, and so we use the same layout for Cargo crates, too.

### Main Perl

- [`subprojects/hydra/`](https://github.com/NixOS/hydra/tree/master/subprojects/hydra)
  — the Perl/Catalyst web application, evaluator scripts, SQL schema, and plugins, plus `wrappers.nix`, which wraps the scripts for each program
- [`subprojects/nix-perl/`](https://github.com/NixOS/hydra/tree/master/subprojects/nix-perl)
  — Perl bindings to the Nix store API

### Rust services and libraries

- [`subprojects/hydra-evaluator/`](https://github.com/NixOS/hydra/tree/master/subprojects/hydra-evaluator)
  — the evaluator
- [`subprojects/hydra-queue-runner/`](https://github.com/NixOS/hydra/tree/master/subprojects/hydra-queue-runner)
  — the queue runner
- [`subprojects/hydra-builder/`](https://github.com/NixOS/hydra/tree/master/subprojects/hydra-builder)
  — the build agent
- [`subprojects/hydra-ws/`](https://github.com/NixOS/hydra/tree/master/subprojects/hydra-ws)
  — the WebSocket service for live build logs
- [`subprojects/hydra-ad-hoc/`](https://github.com/NixOS/hydra/tree/master/subprojects/hydra-ad-hoc)
  — the optional, experimental nix-daemon-protocol endpoint for ad hoc builds
- [`subprojects/crates/`](https://github.com/NixOS/hydra/tree/master/subprojects/crates)
  — libraries they share

### Data

- [`subprojects/hydra-static/`](https://github.com/NixOS/hydra/tree/master/subprojects/hydra-static)
  — the web application's static files
- [`subprojects/proto/`](https://github.com/NixOS/hydra/tree/master/subprojects/proto)
  — Protocol Buffer `.proto` source files (compiled by the `proto` crate's build script)

### Testing and linting

- [`subprojects/hydra-tests/`](https://github.com/NixOS/hydra/tree/master/subprojects/hydra-tests)
  — integration test suite (Perl, using `Test2::V0`, run by `yath`)
- [`subprojects/hydra-perl-linters/`](https://github.com/NixOS/hydra/tree/master/subprojects/hydra-perl-linters)
  — Hydra's own perlcritic policies, and their tests
- [`subprojects/run-perl-linters/`](https://github.com/NixOS/hydra/tree/master/subprojects/run-perl-linters)
  — actually runs the policies from `hydra-perl-linters` over all of Hydra's Perl

### Documentation

- [`subprojects/hydra-manual/`](https://github.com/NixOS/hydra/tree/master/subprojects/hydra-manual)
  — this manual (mdbook)

The build system uses Meson for the Perl components and Cargo for the Rust workspace.

## Database Schema

The canonical schema lives in [`subprojects/hydra/sql/hydra.sql`](https://github.com/NixOS/hydra/blob/master/subprojects/hydra/sql/hydra.sql).
Incremental migrations are in `migrations/upgrade-N.sql`; see the [SQL README](https://github.com/NixOS/hydra/blob/master/subprojects/hydra/sql/README.md) for details on making schema changes.

The database is accessed by both language runtimes: Perl (DBI/DBIx::Class) and Rust (SQLx).

Key tables:

- `Jobsets`
    - populated by calling Nix evaluator
    - every Nix derivation in `release.nix` is a Job
    - `flake`
        - URL to flake, if job is from a flake
        - single-point of configuration for flake builds
        - flake itself contains pointers to dependencies
        - for other builds we need more configuration data
- `JobsetInputs`
    - more configuration for a Job
- `JobsetInputAlts`
    - historical, where you could have more than one alternative for each input
    - it would have done the cross product of all possibilities
    - not used any more, as now every input is unique
    - originally that was to have alternative values for the system parameter
        - `x86-linux`, `x86_64-darwin`
        - turned out not to be a good idea, as job set names did not uniquely identify output
- `Builds`
    - queue: scheduled and finished builds
    - instance of a Job
    - corresponds to a top-level derivation
        - can have many dependencies that don’t have a corresponding build
        - dependencies represented as `BuildSteps`
    - a Job is all the builds with a particular name, e.g.
        - `git.x86_64-linux` is a job
        - there maybe be multiple builds for that job
            - build ID: just an auto-increment number
    - building one thing can actually cause many (hundreds of) derivations to be built
    - for queued builds, the `drv` has to be present in the store
        - otherwise build will fail, e.g. after garbage collection
- `BuildSteps`
    - corresponds to a derivation or substitution
    - are reused through the Nix store
    - may be duplicated for unique derivations due to how they relate to `Jobs`
- `BuildStepOutputs`
    - corresponds directly to derivation outputs
        - `out`, `dev`, ...
- `BuildProducts`
    - not a Nix concept
    - populated from a special file `$out/nix-support/hydra-build-products`
    - used to scrape parts of build results out to the web frontend
        - e.g. manuals, ISO images, etc.
- `BuildMetrics`
    - scrapes data from magic location, similar to `BuildProducts` to show fancy graphs
        - e.g. test coverage, build times, CPU utilization for build
    - `$out/nix-support/hydra-metrics`
- `BuildInputs`
    - probably obsolete
- `JobsetEvalMembers`
    - joins evaluations with jobs
    - huge table, 10k’s of entries for one `nixpkgs` evaluation
    - can be imagined as a subset of the eval cache
        - could in principle use the eval cache

## `release.nix`

- hydra-specific convention to describe the build
- should evaluate to an attribute set that contains derivations
- hydra considers every attribute in that set a job
- every job needs a unique name
    - if you want to build for multiple platforms, you need to reflect that in the name
- hydra does a deep traversal of the attribute set
    - just evaluating the names may take half an hour

## FAQ

Can we imagine Hydra to be a persistence layer for the build graph?

- partially, it lacks a lot of information
  - does not keep edges of the build graph

How does Hydra relate to `nix build`?

- reimplements the top level Nix build loop, scheduling, etc.
- Hydra has to persist build results
- Hydra has more sophisticated remote build execution and scheduling than Nix

Is it conceptually possible to unify Hydra’s capabilities with regular Nix?

- Nix does not have any scheduling, it just traverses the build graph
- Hydra has scheduling in terms of job set priorities, tracks how much of a job set it has worked on
    - makes sure jobs don’t starve each other
- Both Hydra and Nix can dynamically add build jobs at runtime
    - Hydra queued up new jobs dynamically / on-line long before Nix.
    - But now, both Nix and Hydra now have experimental support for [dynamic derivations](https://github.com/NixOS/rfcs/blob/master/rfcs/0092-plan-dynamism.md), where build jobs can produce new derivations at build time
- Hydra queue runner is a long running process
    - Nix takes a static set of jobs, working it off at once
