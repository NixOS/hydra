use strict;
use warnings;
use Test2::V0;
use PolicyTest;

# What isn't parameters, or isn't the request, is allowed.

my $policy = 'Hydra::ProhibitRawRequestParams';

foreach my $code (
    '$c->req->path;',
    '$c->req->header("Referer");',
    '$response->data;',
    '$c->stash->{data};',
) {
    is(violations($policy, $code), 0, "allows: $code");
}

done_testing;
