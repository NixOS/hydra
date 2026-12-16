use strict;
use warnings;
use Test2::V0;
use PolicyTest;

# Only direct arguments of `uri_for` are allowed, as it only copies them into
# a URL.

my $policy = 'Hydra::ProhibitRawRequestParams';

is(violations($policy, '$c->uri_for($c->action, [], $c->req->params);'), 0,
    "allows a direct argument");
is(violations($policy, '$c->uri_for($c->model("DB::Builds")->find($c->req->params->{id}));'), 1,
    "flags one nested deeper, which reaches a query");

done_testing;
