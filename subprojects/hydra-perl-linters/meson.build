project('hydra-perl-linters',
  version: files('version.txt'),
  meson_version: '>= 1.1',
)

# Hydra's perlcritic policies, installed where Perl looks for libraries.
install_subdir('lib' / 'Perl',
  install_dir: get_option('libdir') / 'perl5' / 'site_perl',
)

# The tests of the policies themselves. Applying them to Hydra's code is
# `run-perl-linters`.
yath = find_program('yath', required: get_option('tests'))

if yath.found()
  test('policies',
    yath,
    args: ['test', '-I', meson.current_source_dir() / 'lib', meson.current_source_dir() / 't'],
  )
endif
