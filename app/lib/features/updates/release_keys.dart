/// The public halves of the keys that releases are signed with. Promptly
/// installs an update only when its checksums are signed with one of them.
///
/// `tools/sign-release.sh --new-key` makes a key and adds it here. To change
/// keys, ship a release that has both, signed with the old one, before the
/// first that is signed with the new one.
const releaseKeys = <String>[
];
