use feature 'unicode_strings';
use strict;
use warnings;
use Setup;
use Test2::V0;

# A dynamic derivation input whose producer is already built when the
# consumer is queued. The producer's step is then finished from the start,
# so the derivation it generated never gets a step from the producer
# finishing; the consumer must still wait for that derivation, not become
# runnable with an unresolvable input.

my $ctx = test_context(
    nix_config => qq|
    experimental-features = ca-derivations dynamic-derivations
    |,
);

my $db = $ctx->db();

my $producer_jobset =
    createBaseJobset($db, "dyn-drv-prebuilt-producer", "dyn-drv-prebuilt-producer.nix", $ctx->jobsdir);
ok(evalSucceeds($ctx, $producer_jobset), "Evaluating the producer jobset should succeed");
my @producer_builds = queuedBuildsForJobset($producer_jobset);
is(scalar @producer_builds, 1, "Should queue 1 build (producer)");
ok(runBuilds($ctx, @producer_builds), "The producer build should complete");
my ($producer) = @producer_builds;
$producer->discard_changes;
is($producer->buildstatus, 0, "The producer should succeed");

my $consumer_jobset =
    createBaseJobset($db, "dyn-drv-prebuilt-consumer", "dyn-drv-prebuilt-consumer.nix", $ctx->jobsdir);
ok(evalSucceeds($ctx, $consumer_jobset), "Evaluating the consumer jobset should succeed");
my @consumer_builds = queuedBuildsForJobset($consumer_jobset);
is(scalar @consumer_builds, 1, "Should queue 1 build (consumer)");
ok(runBuilds($ctx, @consumer_builds), "The consumer build should complete");

my ($consumer) = @consumer_builds;
$consumer->discard_changes;
is($consumer->finished, 1, "The consumer should be finished");
is($consumer->buildstatus, 0, "The consumer should succeed");

# The derivation the producer generated is built as part of the consumer.
my @generated = grep {
    my $drv = $_->drvpath // "";
    defined $_->status && $_->status == 0 && $drv =~ m{-prebuilt-hello\.drv$}
} $consumer->buildsteps->all;
is(scalar @generated, 1, "The generated prebuilt-hello.drv should be built for the consumer");

done_testing;
