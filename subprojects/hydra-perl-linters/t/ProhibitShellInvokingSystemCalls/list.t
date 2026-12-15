use strict;
use warnings;
use Test2::V0;
use PolicyTest;

# A list runs the program directly, without the shell, so is allowed.

my $policy = 'Hydra::ProhibitShellInvokingSystemCalls';

foreach my $code (
    'system("ls", "-la");',
    'system "rm", "-rf", $dir;',
    'exec("cat", $file);',
    'system(@command);',
) {
    is(violations($policy, $code), 0, "allows: $code");
}

done_testing;
