use strict;
use warnings;
use Test2::V0;
use PolicyTest;

# Reaching into the request object is flagged, like the methods are.

my $policy = 'Hydra::ProhibitRawRequestParams';

foreach my $code (
    '$c->request->{data};',
    '$c->req->{parameters}->{x};',
) {
    is(violations($policy, $code), 1, "flags: $code");
}

done_testing;
