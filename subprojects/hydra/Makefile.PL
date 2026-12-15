# IMPORTANT: if you delete this file your app will not work as
# expected.  you have been warned
use strict;
use warnings;
use inc::Module::Install;

name 'Hydra';
all_from 'lib/Hydra.pm';

requires 'Catalyst::Runtime' => '5.7015';
requires 'Catalyst::Plugin::Static::Simple';
requires 'Catalyst::Action::RenderView';
requires 'parent';
requires 'Config::General';
catalyst;

install_script glob('script/*.pl');
auto_install;
WriteAll;
