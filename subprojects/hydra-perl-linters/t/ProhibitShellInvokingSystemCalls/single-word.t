use strict;
use warnings;
use Test2::V0;
use PolicyTest;

# A single word leaves the shell nothing to interpret, so is allowed.

my $policy = 'Hydra::ProhibitShellInvokingSystemCalls';

is(violations($policy, 'system("ls");'), 0, 'allows: system("ls");');

done_testing;
