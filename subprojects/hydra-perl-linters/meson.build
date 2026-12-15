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
  perl = find_program('perl', native: true)

  # Through the shared `scripts/yath-job-count.pl`, which runs as many tests
  # at once as there are cores. As it is outside this subproject, it is given
  # by path rather than `files()`.
  yath_job_count = meson.current_source_dir() / '..' / '..' / 'scripts' / 'yath-job-count.pl'

  # Run from this directory, so that test paths given with `--test-args`,
  # which replace the default search, are relative to it.
  test('policies',
    perl,
    args: [
      yath_job_count,
      yath, 'test',
      # Quiet, but verbose about a test that fails.
      '--qvf',
      # The policies, and the tests' shared helper.
      '-I', meson.current_source_dir() / 'lib',
      '-I', meson.current_source_dir() / 't' / 'lib',
      '--default-search', meson.current_source_dir() / 't',
    ],
    workdir: meson.current_source_dir(),
  )
endif
