project('hydra-static',
  version: files('version.txt'),
  meson_version: '>= 1.1',
)

# Static files for the web app, served under `/static`.
#
# Installed as `<datadir>/hydra/static`, so that `<datadir>/hydra` is the
# directory `HYDRA_STATIC_ROOT` names: the one `/static` is served out of.

hydra_static_dir = get_option('datadir') / 'hydra' / 'static'

install_subdir('static',
  install_dir: hydra_static_dir,
  strip_directory: true,
)

## Bootstrap

bootstrap_name = 'bootstrap-4.3.1-dist'
bootstrap = custom_target(
  'extract-bootstrap',
  input: bootstrap_name + '.zip',
  output: bootstrap_name,
  command: ['unzip', '-u', '-d', '@OUTDIR@', '@INPUT@'],
)
custom_target(
  'name-bootstrap',
  input: bootstrap,
  output: 'bootstrap',
  command: ['cp', '-r', '@INPUT@' , '@OUTPUT@'],
  install: true,
  install_dir: hydra_static_dir,
)

## Flot

custom_target(
  'extract-flot',
  input: 'flot-0.8.3.zip',
  output: 'flot',
  command: ['unzip', '-u', '-d', '@OUTDIR@', '@INPUT@'],
  install: true,
  install_dir: hydra_static_dir / 'js',
)

## Fontawesome

fontawesome_name = 'fontawesome-free-5.10.2-web'
fontawesome = custom_target(
  'extract-fontawesome',
  input: fontawesome_name + '.zip',
  output: fontawesome_name,
  command: ['unzip', '-u', '-d', '@OUTDIR@', '@INPUT@'],
)
custom_target(
  'name-fontawesome',
  input: fontawesome,
  output: 'fontawesome',
  command: ['cp', '-r', '@INPUT@' , '@OUTPUT@'],
  install: true,
  install_dir: hydra_static_dir,
)
