project('run-perl-linters',
  version: files('version.txt'),
  meson_version: '>= 1.1',
)

# Applies the linters to Hydra's code. This is the one definition of that,
# used both locally, through the top-level `meson test`, and in CI, by the
# flake's `perlcritic` check.

root = meson.current_source_dir() / '..' / '..'

# Lint all of Hydra's Perl, as `.perlcriticrc` in the root says, with Hydra's
# own policies from `hydra-perl-linters`.
perlcritic = find_program('perlcritic', native: true)
perlcritic_env = environment()
perlcritic_env.prepend('PERL5LIB', root / 'subprojects' / 'hydra-perl-linters' / 'lib')

test('perlcritic',
  perlcritic,
  args: [
    '--quiet',
    'subprojects/hydra/',
    'subprojects/hydra-tests/',
    'subprojects/hydra-perl-linters/',
    'subprojects/nix-perl/',
    'scripts/',
  ],
  workdir: root,
  env: perlcritic_env,
  timeout: -1,
)
