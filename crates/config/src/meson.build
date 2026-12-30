pkgdatadir = get_option('prefix') / get_option('datadir') / meson.project_name()

conf = configuration_data()
conf.set('VERSION', meson.project_version() + version_suffix)
conf.set('GETTEXT_PACKAGE', meson.project_name())
conf.set('LOCALEDIR', get_option('prefix') / get_option('localedir'))
conf.set('PKGDATADIR', pkgdatadir)
conf.set('APPLICATION_ID', application_id)

configure_file(
  input: 'config.rs.in',
  output: 'config.rs',
  configuration: conf,
)
