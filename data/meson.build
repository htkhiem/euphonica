# i18n.merge_file doesn't do @VAR substitutions so we have to do it ourselves first.
desktop_conf = configuration_data()
desktop_conf.set('ICON', application_id)

desktop_file = i18n.merge_file(
  input: configure_file(
    input: 'io.github.htkhiem.Euphonica.desktop.in',
    output: 'io.github.htkhiem.Euphonica.desktop.iconsub',
    configuration: desktop_conf,
  ),
  output: 'io.github.htkhiem.Euphonica.desktop',
  type: 'desktop',
  po_dir: '../po',
  install: true,
  install_dir: get_option('datadir') / 'applications',
)

desktop_utils = find_program('desktop-file-validate', required: false)
if desktop_utils.found()
  test('Validate desktop file', desktop_utils, args: [desktop_file])
endif

appstream_file = i18n.merge_file(
  input: 'io.github.htkhiem.Euphonica.metainfo.xml.in',
  output: 'io.github.htkhiem.Euphonica.metainfo.xml',
  po_dir: '../po',
  install: true,
  install_dir: get_option('datadir') / 'metainfo',
)

appstreamcli = find_program('appstreamcli', required: false, disabler: true)
test(
  'Validate appstream file',
  appstreamcli,
  args: ['validate', '--no-net', '--explain', appstream_file],
)

install_data(
  'io.github.htkhiem.Euphonica.gschema.xml',
  install_dir: get_option('datadir') / 'glib-2.0' / 'schemas',
)
install_data(
  'io.github.htkhiem.Euphonica.SearchProvider.ini',
  install_dir: get_option('datadir') / 'gnome-shell' / 'search-providers',
)

compile_schemas = find_program('glib-compile-schemas', required: false, disabler: true)
test(
  'Validate schema file',
  compile_schemas,
  args: ['--strict', '--dry-run', meson.current_source_dir()],
)

subdir('icons')
subdir('flags')
