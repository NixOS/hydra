package PolicyTest;

# What the policies' tests share: running one policy alone over a snippet of
# code.

use strict;
use warnings;
use Exporter 'import';
use Perl::Critic;

our @EXPORT = qw(violations);

my %critics;

# How many times `$policy` flags `$code`.
sub violations {
    my ($policy, $code) = @_;
    my $critic = $critics{$policy} //= Perl::Critic->new(
        -profile => '',
        '-single-policy' => $policy,
    );
    my @violations = $critic->critique(\$code);
    return scalar @violations;
}

1;
