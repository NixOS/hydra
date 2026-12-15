use strict;
use warnings;
use Test2::V0;
use PolicyTest;

# What isn't the builtin is allowed.

my $policy = 'Hydra::ProhibitShellInvokingSystemCalls';

foreach my $code (
    '$obj->system("ls -la");',
    'my $system = "ls -la";',
) {
    is(violations($policy, $code), 0, "allows: $code");
}

done_testing;
