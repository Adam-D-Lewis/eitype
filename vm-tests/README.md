# Desktop VM tests (work in progress)

Boots a real desktop in a NixOS VM, runs eitype from this checkout, and compares
the text a window receives with what was sent. Needs Nix, KVM, about 4 GB of free
memory, and nixpkgs with Plasma 6 / GNOME 50 (written against nixpkgs `d2459b1`:
Plasma 6.6.6, GNOME Shell 50.6).

```sh
nix-build kde.nix -A driver -o result-kde && ./result-kde/bin/nixos-test-driver -o out-kde
nix-build gnome.nix -A driver -o result-gnome && ./result-gnome/bin/nixos-test-driver -o out-gnome
```

`-o` must name an existing directory. Look for lines starting with `RESULT`; a
failed check prints FAIL but doesn't fail the run yet.
Pass `--arg nixpkgs /path/to/nixpkgs` to use a specific nixpkgs.
