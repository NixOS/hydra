use strict;
use warnings;
use Test2::V0;
use Perl::Critic;

my $critic = Perl::Critic->new(
    -profile => '',
    '-single-policy' => 'Hydra::ProhibitShellInvokingSystemCalls',
);

sub violations {
    my ($code) = @_;
    my @violations = $critic->critique(\$code);
    return scalar @violations;
}

foreach my $code (
    'system("ls -la");',
    'system "rm -rf $dir";',
    'exec("cat $file | head");',
    'my $x = system("echo hi");',
) {
    is(violations($code), 1, "flags: $code");
}

foreach my $code (
    'system("ls", "-la");',
    'system "rm", "-rf", $dir;',
    'exec("cat", $file);',
    'system(@command);',
    'system("ls");',
    '$obj->system("ls -la");',
    'my $system = "ls -la";',
) {
    is(violations($code), 0, "allows: $code");
}

done_testing;
