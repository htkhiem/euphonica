pkgdatadir = get_option('prefix') / get_option('datadir') / meson.project_name()
gnome = import('gnome')

gnome.compile_resources(
  meson.project_name(),
  'euphonica.gresource.xml',
  gresource_bundle: true,
  install: true,
  install_dir: pkgdatadir,
)

cargo_env = {'CARGO_HOME': meson.project_build_root() / 'cargo-home'}

cargo_cmd = [
  find_program('cargo'),
  'build',
  '--package', meson.project_name(),
  '--manifest-path', meson.project_source_root() / 'Cargo.toml',
  '--target-dir', meson.project_build_root() / 'src',
]

if get_option('buildtype') == 'release'
  cargo_cmd += ['--release']
  rust_target = 'release'
else
  rust_target = 'debug'
endif

cargo_cmd += ['&&', 'cp', 'src' / rust_target / meson.project_name(), '@OUTPUT@']

cargo_build = custom_target(
  'cargo-build',
  build_by_default: true,
  build_always_stale: true,
  output: meson.project_name(),
  console: true,
  install: true,
  install_dir: get_option('bindir'),
  env: cargo_env,
  command: cargo_cmd,
)
