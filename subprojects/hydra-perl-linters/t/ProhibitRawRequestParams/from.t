use strict;
use warnings;
use Test2::V0;
use PolicyTest;

# The source that `requestParams` decodes is allowed.

my $policy = 'Hydra::ProhibitRawRequestParams';

foreach my $code (
    'requestParams($c, {}, from => $c->request->params);',
    'requestParams($c, {}, from => $c->request->data // {}, quiet => 1);',
) {
    is(violations($policy, $code), 0, "allows: $code");
}

done_testing;
