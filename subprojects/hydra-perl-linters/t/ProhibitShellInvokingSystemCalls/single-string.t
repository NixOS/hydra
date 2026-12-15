use strict;
use warnings;
use Test2::V0;
use PolicyTest;

# A single string goes through the shell, so is flagged.

my $policy = 'Hydra::ProhibitShellInvokingSystemCalls';

foreach my $code (
    'system("ls -la");',
    'system "rm -rf $dir";',
    'exec("cat $file | head");',
    'my $x = system("echo hi");',
) {
    is(violations($policy, $code), 1, "flags: $code");
}

done_testing;
