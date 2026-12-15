#!/usr/bin/env perl

# Runs the command it is given, defaulting `yath`'s job count to the number of
# cores Nix gives builds, so that a test suite run through it runs as many
# test files at once. A job count given otherwise is left alone.

use strict;
use warnings;

if (defined $ENV{NIX_BUILD_CORES}
    and not defined $ENV{YATH_JOB_COUNT}
    and not defined $ENV{T2_HARNESS_JOB_COUNT}
    and not defined $ENV{HARNESS_JOB_COUNT}) {
    $ENV{YATH_JOB_COUNT} = $ENV{NIX_BUILD_CORES};
    print STDERR "yath-job-count.pl: Defaulting \$YATH_JOB_COUNT to \$NIX_BUILD_CORES ($ENV{NIX_BUILD_CORES})\n";
}

exec(@ARGV) or die "Failed to execute $ARGV[0]: $!\n";
