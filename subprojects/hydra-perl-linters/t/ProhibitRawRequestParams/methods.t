use strict;
use warnings;
use Test2::V0;
use PolicyTest;

# Methods returning parameters or the body are flagged.

my $policy = 'Hydra::ProhibitRawRequestParams';

foreach my $code (
    '$c->req->params->{x};',
    '$c->request->param("x");',
    '$c->request->data;',
    '%{$c->req->query_params};',
    '$c->request->body_params;',
) {
    is(violations($policy, $code), 1, "flags: $code");
}

done_testing;
