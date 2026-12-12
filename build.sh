#!/usr/bin/env bash
# Tests anytap and builds bin/anytap, what the npm package ships. Needs cargo (Rust 1.89+).
set -euo pipefail
cd "$(dirname "$0")"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
# No path of this Mac ends up in the binary.
export RUSTFLAGS="--remap-path-prefix=$HOME=/build --remap-path-prefix=$PWD=/src"
cargo test --release --locked
cargo build --release --locked --target aarch64-apple-darwin
mkdir -p bin
# A new file: macOS kills a program written over one it has run.
rm -f bin/anytap
cp "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/anytap" bin/
# The notices of the libraries inside.
cargo metadata --format-version 1 --locked --filter-platform aarch64-apple-darwin | perl -e '
use strict; use warnings; use JSON::PP; use File::Basename;
local $/; my $meta = decode_json(<STDIN>);
my (%names, @order);
for my $p (@{$meta->{packages}}) {
    next unless defined $p->{source};
    my $name = "$p->{name} $p->{version} (" . ($p->{license} // "see below") . ")";
    my $dir = dirname($p->{manifest_path});
    opendir(my $dh, $dir) or die; my @files = sort grep { -f "$dir/$_" && /^(LICENSE|LICENCE|COPYING|NOTICE)/i } readdir $dh; closedir $dh;
    my @texts = map { open(my $fh, "<:raw", "$dir/$_") or die; my $t = <$fh>; $t =~ s/^\s+|\s+$//g; $t } @files;
    my $text = join "\n\n", @texts;
    push @order, $text unless exists $names{$text};
    push @{$names{$text}}, $name;
}
print join("\n", @{$names{$_}}) . "\n\n$_\n\n" . ("-" x 78) . "\n" for @order;
' > bin/THIRD-PARTY.txt
bin/anytap --version
