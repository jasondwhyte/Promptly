import 'dart:io' show Platform;

import 'package:material_ui/material_ui.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:go_router/go_router.dart';

import '../../core/clipboard.dart';
import '../../core/engine/engine.dart';
import '../../core/theme/theme.dart';
import '../../core/theme/tokens.dart';
import '../hosts/inheritance.dart';
import '../lock/app_lock.dart';
import '../hosts/models.dart';
import '../hosts/repositories.dart';
import '../shell/empty_state.dart';
import 'join_code_view.dart';
import 'sync_providers.dart';

/// Where the vault lives and how it is doing. Before setup this is the
/// wizard: pick a place, pick a passphrase, write the recovery code down.
class SyncScreen extends ConsumerWidget {
  const SyncScreen({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final status = ref.watch(syncStatusProvider).value;
    final pending = ref.watch(pendingRecoveryProvider);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        PageHeader(
          title: 'Sync',
          leading: IconButton(
            tooltip: 'Back to settings',
            onPressed: () => context.go('/settings'),
            icon: const Icon(Icons.arrow_back),
          ),
        ),
        Expanded(
          child: pending != null
              ? RecoveryPanel(
                  result: pending,
                  onDone: () {
                    ref.read(pendingRecoveryProvider.notifier).set(null);
                    context.go('/settings');
                  },
                )
              : status == null
                  ? const Center(child: CircularProgressIndicator())
                  : status.configured
                      ? _ConfiguredView(status: status)
                      : const SetupWizard(),
        ),
      ],
    );
  }
}

// ---- Setup -----------------------------------------------------------------

enum _Place { folder, sftp, none }

enum _Step { place, folder, server, create, join }

/// What opens the vault when joining: its passphrase, its recovery code,
/// or a join code copied from a device already in it.
enum _JoinWith { passphrase, recoveryCode, joinCode }

class SetupWizard extends ConsumerStatefulWidget {
  const SetupWizard({super.key});

  @override
  ConsumerState<SetupWizard> createState() => _SetupWizardState();
}

class _SetupWizardState extends ConsumerState<SetupWizard> {
  _Step _step = _Step.place;
  _Place _place = _Place.folder;
  late final TextEditingController _path = TextEditingController(text: _defaultFolder());
  late final TextEditingController _name = TextEditingController(text: _defaultName());
  final _pass = TextEditingController();
  final _confirm = TextEditingController();
  final _code = TextEditingController();
  final _joinCode = TextEditingController();
  final _remote = TextEditingController(text: 'Promptly Vault');
  String? _hostId;
  _JoinWith _joinWith = _JoinWith.passphrase;
  bool _busy = false;
  String? _error;

  String _defaultFolder() {
    final home = Platform.environment['HOME'] ?? Platform.environment['USERPROFILE'] ?? '';
    return home.isEmpty ? 'Promptly Vault' : '$home/Promptly Vault';
  }

  String _defaultName() {
    try {
      return ref.read(engineProvider).syncDefaultDeviceName();
    } catch (_) {
      return 'This device';
    }
  }

  @override
  void dispose() {
    _path.dispose();
    _name.dispose();
    _pass.dispose();
    _confirm.dispose();
    _code.dispose();
    _joinCode.dispose();
    _remote.dispose();
    super.dispose();
  }

  void _continueFromPlace() {
    switch (_place) {
      case _Place.folder:
        setState(() => _step = _Step.folder);
      case _Place.sftp:
        setState(() => _step = _Step.server);
      case _Place.none:
        context.go('/settings');
    }
  }

  void _continueFromFolder() {
    final path = _path.text.trim();
    if (path.isEmpty) {
      setState(() => _error = 'Pick a folder.');
      return;
    }
    final exists = ref.read(engineProvider).syncFolderHasVault(path);
    setState(() {
      _error = null;
      _step = exists ? _Step.join : _Step.create;
    });
  }

  Future<void> _continueFromServer() async {
    final hostId = _hostId;
    if (hostId == null) {
      setState(() => _error = 'Pick a host.');
      return;
    }
    if (_remote.text.trim().isEmpty) {
      setState(() => _error = 'Name a folder on the server.');
      return;
    }
    // Setting sync up is the person's own use of the host's key, so it is
    // unlocked like any other; after that, sync uses it in the background.
    final hosts = ref.read(hostsProvider);
    final host = hosts.where((h) => h.id == hostId).firstOrNull;
    final usesKey = host != null && reachingUsesKey(host, hosts, ref.read(groupsProvider));
    if (usesKey && !await ref.read(appLockProvider.notifier).unlockKeys()) {
      setState(() => _error = 'The host\'s SSH key stays locked, so Promptly did not connect.');
      return;
    }
    setState(() {
      _busy = true;
      _error = null;
    });
    try {
      final exists = await ref.read(engineProvider).syncSftpFolderHasVault(hostId, _remote.text.trim());
      setState(() => _step = exists ? _Step.join : _Step.create);
    } catch (e) {
      setState(() => _error = e is String ? e : e.toString());
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _create() async {
    // No rules about length or kinds of character: only a passphrase that
    // would be guessed almost at once is refused, and the meter says why.
    final check = ref.read(engineProvider).syncPassphraseCheck(_pass.text);
    if (!check.allowed) {
      setState(() => _error = check.advice);
      return;
    }
    if (_pass.text != _confirm.text) {
      setState(() => _error = 'The two passphrases differ.');
      return;
    }
    setState(() {
      _busy = true;
      _error = null;
    });
    // Held before waiting: this wizard can be gone by the time the result
    // comes, and the recovery code must still reach the screen.
    final engine = ref.read(engineProvider);
    final pending = ref.read(pendingRecoveryProvider.notifier);
    try {
      final result = _place == _Place.sftp
          ? await engine.syncCreateSftp(_hostId!, _remote.text.trim(), _pass.text, _name.text.trim())
          : await engine.syncCreateLocalFolder(_path.text.trim(), _pass.text, _name.text.trim());
      // Shown by the screen above, so it survives the status flipping to configured.
      pending.set(result);
    } catch (e) {
      if (mounted) setState(() => _error = e is String ? e : e.toString());
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _join() async {
    setState(() {
      _busy = true;
      _error = null;
    });
    try {
      final engine = ref.read(engineProvider);
      final passphrase = _joinWith == _JoinWith.passphrase ? _pass.text : null;
      final recoveryCode = _joinWith == _JoinWith.recoveryCode ? _code.text : null;
      final joinCode = _joinWith == _JoinWith.joinCode ? _joinCode.text.trim() : null;
      if (_place == _Place.sftp) {
        await engine.syncJoinSftp(
          _hostId!,
          _remote.text.trim(),
          passphrase: passphrase,
          recoveryCode: recoveryCode,
          joinCode: joinCode,
          deviceName: _name.text.trim(),
        );
      } else {
        await engine.syncJoinLocalFolder(
          _path.text.trim(),
          passphrase: passphrase,
          recoveryCode: recoveryCode,
          joinCode: joinCode,
          deviceName: _name.text.trim(),
        );
      }
      // The status stream flips the screen to the configured view.
    } catch (e) {
      setState(() => _error = e is String ? e : e.toString());
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return SingleChildScrollView(
      padding: const EdgeInsets.fromLTRB(20, 0, 20, 24),
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 640),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            ...switch (_step) {
              _Step.place => _placeStep(t),
              _Step.folder => _folderStep(t),
              _Step.server => _serverStep(t),
              _Step.create => _createStep(t),
              _Step.join => _joinStep(t),
            },
            if (_error != null) ...[
              const SizedBox(height: 12),
              Text(_error!, key: const Key('sync-error'), style: TextStyle(color: t.danger, fontSize: 13)),
            ],
          ],
        ),
      ),
    );
  }

  List<Widget> _placeStep(PromptlyTokens t) => [
        Text('Where should Promptly keep your vault?',
            style: TextStyle(fontSize: 22, fontWeight: FontWeight.w700, color: t.text, letterSpacing: -0.3)),
        const SizedBox(height: 8),
        Text(
          'A small encrypted folder with your hosts, keys and snippets. It is locked on this device before it goes anywhere, and Promptly never runs a server.',
          style: TextStyle(color: t.muted, height: 1.45),
        ),
        const SizedBox(height: 18),
        _PlaceOption(
          key: const Key('sync-option-folder'),
          icon: Icons.folder_outlined,
          name: 'A folder on this computer',
          description:
              'Point it at a folder that Syncthing, Dropbox, iCloud Drive, Google Drive or any other sync client mirrors. The transport is theirs; the encryption is ours.',
          selected: _place == _Place.folder,
          onTap: () => setState(() => _place = _Place.folder),
        ),
        const SizedBox(height: 8),
        _PlaceOption(
          key: const Key('sync-option-sftp'),
          icon: Icons.dns_outlined,
          name: 'Your own server',
          description: 'SFTP to a host you already have in Promptly, with its saved password or key. Zero new accounts.',
          selected: _place == _Place.sftp,
          onTap: () => setState(() => _place = _Place.sftp),
        ),
        const SizedBox(height: 8),
        _PlaceOption(
          key: const Key('sync-option-none'),
          icon: Icons.computer_outlined,
          name: 'This device only',
          description: 'No sync for now. You can turn it on later.',
          selected: _place == _Place.none,
          onTap: () => setState(() => _place = _Place.none),
        ),
        const SizedBox(height: 16),
        Container(
          padding: const EdgeInsets.all(12),
          decoration: BoxDecoration(
            border: Border.all(color: t.border),
            borderRadius: BorderRadius.circular(PromptlyTokens.panelRadius),
          ),
          child: Row(
            children: [
              Icon(Icons.lock_outline, size: 18, color: t.accent),
              const SizedBox(width: 10),
              Expanded(
                child: Text(
                  'A whole vault is usually under 100 KB. Every option has a free tier thousands of times bigger. This costs you nothing, ever.',
                  style: TextStyle(fontSize: 12, color: t.muted, height: 1.4),
                ),
              ),
            ],
          ),
        ),
        const SizedBox(height: 16),
        FilledButton(key: const Key('sync-continue'), onPressed: _continueFromPlace, child: const Text('Continue')),
      ];

  List<Widget> _folderStep(PromptlyTokens t) => [
        _Heading('Which folder?'),
        const SizedBox(height: 8),
        Text(
          'An empty folder starts a new vault. A folder that already holds one lets this device join it.',
          style: TextStyle(color: t.muted, height: 1.45),
        ),
        const SizedBox(height: 16),
        _Label('Folder'),
        TextField(
          key: const Key('sync-path'),
          controller: _path,
          autocorrect: false,
          smartDashesType: SmartDashesType.disabled,
          smartQuotesType: SmartQuotesType.disabled,
          style: monoStyle(context, size: 13),
          decoration: const InputDecoration(hintText: '/home/you/Promptly Vault'),
        ),
        const SizedBox(height: 12),
        _Label('This device is called'),
        TextField(
          key: const Key('sync-device-name'),
          controller: _name,
          decoration: const InputDecoration(hintText: 'Work laptop'),
        ),
        const SizedBox(height: 16),
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: [
            OutlinedButton(onPressed: () => setState(() => _step = _Step.place), child: const Text('Back')),
            FilledButton(key: const Key('sync-folder-continue'), onPressed: _continueFromFolder, child: const Text('Continue')),
          ],
        ),
      ];

  List<Widget> _serverStep(PromptlyTokens t) {
    final groups = ref.watch(groupsProvider);
    // A key from the host's group counts, as it does when sync connects.
    final hosts = ref.watch(hostsProvider).where((h) {
      final auth = Inherited(h, groups).auth;
      return auth.kind == AuthKind.identity || (auth.kind == AuthKind.password && auth.passwordSecretId != null);
    }).toList();
    return [
      const _Heading('Which server?'),
      const SizedBox(height: 8),
      Text(
        'A host you have saved with a password or a key. Promptly keeps the vault in a folder in that login\'s home over SFTP, and uses the saved login for every sync. Connect to it in the terminal once first, so its host key is trusted.',
        style: TextStyle(color: t.muted, height: 1.45),
      ),
      const SizedBox(height: 16),
      const _Label('Host'),
      if (hosts.isEmpty)
        Text(
          'No saved host has a stored password or key yet. Add one on the Hosts tab, with "remember" ticked or a key picked.',
          style: TextStyle(color: t.warning, fontSize: 13),
        )
      else
        DropdownButtonFormField<String>(
          key: const Key('sync-host'),
          initialValue: _hostId,
          hint: const Text('Pick a host'),
          items: [
            for (final h in hosts)
              DropdownMenuItem(
                value: h.id,
                child: Text('${h.label}  ·  ${h.username}@${h.hostname}', style: monoStyle(context, size: 13)),
              ),
          ],
          onChanged: (v) => setState(() => _hostId = v),
        ),
      const SizedBox(height: 12),
      const _Label('Folder on the server'),
      TextField(
        key: const Key('sync-remote'),
        controller: _remote,
        autocorrect: false,
        smartDashesType: SmartDashesType.disabled,
        smartQuotesType: SmartQuotesType.disabled,
        style: monoStyle(context, size: 13),
        decoration: const InputDecoration(hintText: 'Promptly Vault'),
      ),
      const SizedBox(height: 12),
      const _Label('This device is called'),
      TextField(
        key: const Key('sync-device-name'),
        controller: _name,
        decoration: const InputDecoration(hintText: 'Work laptop'),
      ),
      const SizedBox(height: 16),
      Wrap(
        spacing: 8,
        runSpacing: 8,
        children: [
          OutlinedButton(onPressed: _busy ? null : () => setState(() => _step = _Step.place), child: const Text('Back')),
          FilledButton(
            key: const Key('sync-server-continue'),
            onPressed: _busy || hosts.isEmpty ? null : _continueFromServer,
            child: Text(_busy ? 'Connecting…' : 'Continue'),
          ),
        ],
      ),
    ];
  }

  List<Widget> _createStep(PromptlyTokens t) => [
        _Heading('Choose a passphrase'),
        const SizedBox(height: 8),
        Text(
          'It locks the vault. Promptly cannot reset it: if you forget it, only the recovery code on the next screen can open the vault. A few words that don\'t belong together are hard to guess and easy to remember.',
          style: TextStyle(color: t.muted, height: 1.45),
        ),
        const SizedBox(height: 12),
        const LoseBothWarning(key: Key('sync-lose-both-passphrase')),
        const SizedBox(height: 16),
        _Label('Passphrase'),
        TextField(key: const Key('sync-passphrase'), controller: _pass, obscureText: true, autofocus: true),
        PassphraseMeter(controller: _pass),
        const SizedBox(height: 12),
        _Label('Again'),
        TextField(
          key: const Key('sync-passphrase-confirm'),
          controller: _confirm,
          obscureText: true,
          onSubmitted: (_) => _create(),
        ),
        const SizedBox(height: 16),
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: [
            OutlinedButton(onPressed: _busy ? null : () => setState(() => _step = _place == _Place.sftp ? _Step.server : _Step.folder), child: const Text('Back')),
            FilledButton(
              key: const Key('sync-create'),
              onPressed: _busy ? null : _create,
              child: Text(_busy ? 'Creating…' : 'Create the vault'),
            ),
          ],
        ),
      ];

  List<Widget> _joinStep(PromptlyTokens t) => [
        _Heading('This folder already holds a vault'),
        const SizedBox(height: 8),
        Text(
          switch (_joinWith) {
            _JoinWith.passphrase => 'Type its passphrase and this device joins it.',
            _JoinWith.recoveryCode => 'Type the recovery code you wrote down when the vault was made.',
            _JoinWith.joinCode =>
              'On a device already in the vault, open Settings, Sync, Add another device, Show code, and tap Copy as text. '
                  'Paste it here. Scanning the QR code is not available yet.',
          },
          style: TextStyle(color: t.muted, height: 1.45),
        ),
        const SizedBox(height: 16),
        ...switch (_joinWith) {
          _JoinWith.recoveryCode => [
              _Label('Recovery code'),
              TextField(
                key: const Key('sync-recovery-input'),
                controller: _code,
                autocorrect: false,
                smartDashesType: SmartDashesType.disabled,
                smartQuotesType: SmartQuotesType.disabled,
                autofocus: true,
                style: monoStyle(context, size: 14),
                decoration: const InputDecoration(hintText: 'XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX'),
                onSubmitted: (_) => _join(),
              ),
            ],
          _JoinWith.joinCode => [
              _Label('Join code'),
              TextField(
                key: const Key('sync-join-code'),
                controller: _joinCode,
                autocorrect: false,
                smartDashesType: SmartDashesType.disabled,
                smartQuotesType: SmartQuotesType.disabled,
                autofocus: true,
                minLines: 2,
                maxLines: 4,
                style: monoStyle(context, size: 12),
                decoration: const InputDecoration(hintText: '{"v":1,"vault_id":…}'),
              ),
            ],
          _JoinWith.passphrase => [
              _Label('Passphrase'),
              TextField(
                key: const Key('sync-join-passphrase'),
                controller: _pass,
                obscureText: true,
                autofocus: true,
                onSubmitted: (_) => _join(),
              ),
            ],
        },
        Wrap(
          children: [
            for (final other in _JoinWith.values)
              if (other != _joinWith)
                TextButton(
                  key: Key('sync-join-with-${other.name}'),
                  onPressed: () => setState(() {
                    _joinWith = other;
                    _error = null;
                  }),
                  child: Text(switch (other) {
                    _JoinWith.passphrase => 'Use the passphrase instead',
                    _JoinWith.recoveryCode => 'Use a recovery code instead',
                    _JoinWith.joinCode => 'Use a join code instead',
                  }),
                ),
          ],
        ),
        const SizedBox(height: 8),
        Wrap(
          spacing: 8,
          runSpacing: 8,
          children: [
            OutlinedButton(onPressed: _busy ? null : () => setState(() => _step = _place == _Place.sftp ? _Step.server : _Step.folder), child: const Text('Back')),
            FilledButton(
              key: const Key('sync-join'),
              onPressed: _busy ? null : _join,
              child: Text(_busy ? 'Joining…' : 'Join the vault'),
            ),
          ],
        ),
      ];
}

/// The recovery code, shown once, with a checkbox standing between the
/// person and the Done button.
class RecoveryPanel extends StatefulWidget {
  const RecoveryPanel({super.key, required this.result, required this.onDone});

  final SyncSetupResult result;
  final VoidCallback onDone;

  @override
  State<RecoveryPanel> createState() => _RecoveryPanelState();
}

class _RecoveryPanelState extends State<RecoveryPanel> {
  bool _wroteDown = false;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return SingleChildScrollView(
      padding: const EdgeInsets.fromLTRB(20, 0, 20, 24),
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 640),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            const _Heading('Write this down'),
            const SizedBox(height: 8),
            Text(
              'This recovery code opens the vault if you ever forget the passphrase. Promptly does not keep it and cannot show it again. Put it somewhere safe, away from this device.',
              style: TextStyle(color: t.muted, height: 1.45),
            ),
            const SizedBox(height: 12),
            const LoseBothWarning(key: Key('sync-lose-both-recovery')),
            const SizedBox(height: 16),
            Container(
              padding: const EdgeInsets.all(16),
              decoration: BoxDecoration(
                color: t.surface,
                border: Border.all(color: t.accent, width: 1.5),
                borderRadius: BorderRadius.circular(PromptlyTokens.panelRadius),
              ),
              child: Row(
                children: [
                  Expanded(
                    child: Text(
                      widget.result.recoveryCode,
                      key: const Key('sync-recovery-code'),
                      style: monoStyle(context, size: 18, weight: FontWeight.w600, color: t.text),
                    ),
                  ),
                  IconButton(
                    tooltip: 'Copy',
                    icon: const Icon(Icons.copy),
                    onPressed: () async {
                      await copySecret(widget.result.recoveryCode);
                      if (context.mounted) notYet(context, 'Copied. Paste it somewhere safe; it leaves the clipboard after a minute, or when you come back to Promptly.');
                    },
                  ),
                ],
              ),
            ),
            const SizedBox(height: 12),
            CheckboxListTile(
              key: const Key('sync-wrote-it-down'),
              value: _wroteDown,
              onChanged: (v) => setState(() => _wroteDown = v ?? false),
              controlAffinity: ListTileControlAffinity.leading,
              contentPadding: EdgeInsets.zero,
              title: const Text('I have written it down somewhere safe'),
            ),
            const SizedBox(height: 8),
            FilledButton(
              key: const Key('sync-done'),
              onPressed: _wroteDown ? widget.onDone : null,
              child: const Text('Done'),
            ),
          ],
        ),
      ),
    );
  }
}

/// Said on the passphrase step and again with the recovery code, so setup
/// says it twice (VAULT.md section 14): losing both loses the data, and
/// nobody can help.
class LoseBothWarning extends StatelessWidget {
  const LoseBothWarning({super.key});

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Container(
      padding: const EdgeInsets.all(12),
      decoration: BoxDecoration(
        border: Border.all(color: t.warning),
        borderRadius: BorderRadius.circular(PromptlyTokens.panelRadius),
      ),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Icon(Icons.warning_amber_rounded, size: 18, color: t.warning),
          const SizedBox(width: 10),
          Expanded(
            child: Text(
              'If you lose both the passphrase and the recovery code, the data in the vault is gone for good. '
              'Nobody can get it back, not even Promptly.',
              style: TextStyle(fontSize: 13, color: t.text, height: 1.4),
            ),
          ),
        ],
      ),
    );
  }
}

class _Heading extends StatelessWidget {
  const _Heading(this.text);
  final String text;

  @override
  Widget build(BuildContext context) => Text(
        text,
        style: TextStyle(fontSize: 22, fontWeight: FontWeight.w700, color: context.tokens.text, letterSpacing: -0.3),
      );
}

class _Label extends StatelessWidget {
  const _Label(this.text);
  final String text;

  @override
  Widget build(BuildContext context) => Padding(
        padding: const EdgeInsets.only(bottom: 6),
        child: Text(text, style: TextStyle(fontSize: 12, fontWeight: FontWeight.w600, color: context.tokens.muted)),
      );
}

class _PlaceOption extends StatelessWidget {
  const _PlaceOption({
    super.key,
    required this.icon,
    required this.name,
    required this.description,
    required this.selected,
    required this.onTap,
  });

  final IconData icon;
  final String name;
  final String description;
  final bool selected;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return InkWell(
      onTap: onTap,
      borderRadius: BorderRadius.circular(PromptlyTokens.panelRadius),
      child: Container(
        padding: const EdgeInsets.all(12),
        decoration: BoxDecoration(
          color: t.surface,
          border: Border.all(color: selected ? t.accent : t.border, width: selected ? 1.5 : 1),
          borderRadius: BorderRadius.circular(PromptlyTokens.panelRadius),
        ),
        child: Row(
          children: [
            Icon(icon, color: selected ? t.accent : t.muted),
            const SizedBox(width: 12),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(name, style: TextStyle(fontWeight: FontWeight.w600, color: t.text)),
                  const SizedBox(height: 2),
                  Text(description, style: TextStyle(fontSize: 12, color: t.muted, height: 1.4)),
                ],
              ),
            ),
            const SizedBox(width: 8),
            Icon(selected ? Icons.radio_button_checked : Icons.radio_button_off, color: selected ? t.accent : t.muted),
          ],
        ),
      ),
    );
  }
}

// ---- Configured ------------------------------------------------------------

enum _RemoveChoice { remove, removeAndRekey }

class _ConfiguredView extends ConsumerWidget {
  const _ConfiguredView({required this.status});

  final SyncStatus status;

  Future<void> _syncNow(BuildContext context, WidgetRef ref) async {
    try {
      await ref.read(engineProvider).syncNow();
    } catch (e) {
      if (context.mounted) notYet(context, 'Sync failed: $e');
    }
  }

  Future<void> _disconnect(BuildContext context, WidgetRef ref) async {
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Disconnect this device?'),
        content: const Text(
          'Your hosts, keys and snippets stay on this device and keep working. They just stop syncing until you set the vault up again.',
        ),
        actions: [
          TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('Cancel')),
          FilledButton(onPressed: () => Navigator.pop(ctx, true), child: const Text('Disconnect')),
        ],
      ),
    );
    if (ok == true) {
      try {
        await ref.read(engineProvider).syncDisconnect();
      } catch (e) {
        if (context.mounted) notYet(context, 'Could not disconnect: $e');
      }
    }
  }

  Future<void> _remove(BuildContext context, WidgetRef ref, SyncDevice d) async {
    final lock = ref.read(appLockProvider.notifier);
    final choice = await showDialog<_RemoveChoice>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text('Remove ${d.name}?'),
        content: SizedBox(
          width: 420,
          child: Text(
            '${d.name} stops syncing: anything it changes from now on is ignored, and its folder in the vault is tidied away later. '
            'It keeps the copy of your hosts, keys and snippets it already has.\n\n'
            'If it was lost or stolen, choose Remove and re-key. The vault gets a new key and passphrase, so ${d.name} cannot read anything new. '
            'Then change the passwords and keys it had.',
            style: const TextStyle(height: 1.4),
          ),
        ),
        actions: [
          TextButton(onPressed: () => Navigator.pop(ctx), child: const Text('Cancel')),
          OutlinedButton(
            key: const Key('sync-remove-confirm'),
            onPressed: () => Navigator.pop(ctx, _RemoveChoice.remove),
            child: const Text('Remove'),
          ),
          FilledButton(
            key: const Key('sync-remove-rekey'),
            onPressed: () => Navigator.pop(ctx, _RemoveChoice.removeAndRekey),
            child: const Text('Remove and re-key'),
          ),
        ],
      ),
    );
    if (choice == null || !context.mounted) return;
    // Held before waiting: the person may leave the screen, but a re-key
    // they asked for must still happen and its new code must still be shown.
    final engine = ref.read(engineProvider);
    final pending = ref.read(pendingRecoveryProvider.notifier);
    final fail = _failNote(context);
    if (!await lock.confirmVaultAccess('Remove ${d.name} from the vault')) return;
    if (!context.mounted) return;
    // Asked before anything happens, so cancelling it removes nothing.
    final passphrase = choice == _RemoveChoice.removeAndRekey ? await _askRekeyPassphrase(context) : null;
    if (choice == _RemoveChoice.removeAndRekey && passphrase == null) return;
    try {
      await engine.syncRemoveDevice(d.id);
    } catch (e) {
      fail('Could not remove: $e');
      return;
    }
    if (passphrase != null) await _rotate(fail, engine, pending, passphrase);
  }

  Future<String?> _askRekeyPassphrase(BuildContext context) => showDialog<String>(
        context: context,
        builder: (_) => const _NewPassphraseDialog(
          keyPrefix: 'sync-rekey',
          title: 'Re-key the vault',
          body: 'The vault gets a new key, locked with a new passphrase you choose now (not the current one), and a new recovery code. '
              'Removed devices, and anyone else with only the old key, cannot read anything written from now on. '
              'Your other devices ask for the new passphrase once.',
          action: 'Re-key',
        ),
      );

  /// Shows a note on whichever screen the person is on by then: a re-key or
  /// a removal goes on after they leave this one, and its failure matters.
  void Function(String) _failNote(BuildContext context) {
    final messenger = ScaffoldMessenger.of(context);
    return (message) {
      if (!messenger.mounted) return;
      messenger
        ..hideCurrentSnackBar()
        ..showSnackBar(SnackBar(content: Text(message)));
    };
  }

  Future<void> _rotate(void Function(String) fail, Engine engine, PendingRecovery pending, String passphrase) async {
    try {
      // The new recovery code, shown by the screen above like a fresh setup.
      pending.set(await engine.syncRotateKey(passphrase));
    } catch (e) {
      fail('Could not re-key: $e');
    }
  }

  Future<void> _rekey(BuildContext context, WidgetRef ref) async {
    final engine = ref.read(engineProvider);
    final pending = ref.read(pendingRecoveryProvider.notifier);
    final fail = _failNote(context);
    if (!await ref.read(appLockProvider.notifier).confirmVaultAccess('Re-key the vault')) return;
    if (!context.mounted) return;
    final passphrase = await _askRekeyPassphrase(context);
    if (passphrase != null) await _rotate(fail, engine, pending, passphrase);
  }

  /// The join code opens the whole vault, so it is shown only after a
  /// fresh check.
  Future<void> _showQr(BuildContext context, WidgetRef ref) async {
    final engine = ref.read(engineProvider);
    if (!await ref.read(appLockProvider.notifier).confirmVaultAccess('Show the join code')) return;
    if (!context.mounted) return;
    final String? payload;
    try {
      payload = engine.syncQrPayload();
    } catch (e) {
      notYet(context, 'Could not make a code: $e');
      return;
    }
    if (payload == null) return;
    showJoinCode(context, payload);
  }

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final t = context.tokens;
    final kb = (status.vaultBytes / 1024).toStringAsFixed(status.vaultBytes < 10240 ? 1 : 0);
    return PullToSync(
      enabled: true,
      child: ListView(
        padding: const EdgeInsets.fromLTRB(20, 0, 20, 24),
        children: [
          if (status.attention case final attention?) ...[
            AttentionCard(attention: attention, message: status.lastError ?? ''),
            const SizedBox(height: 16),
          ],
          Card(
            child: Padding(
              padding: const EdgeInsets.all(16),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  // The button drops below the status on a narrow phone at
                  // large text.
                  Wrap(
                    alignment: WrapAlignment.spaceBetween,
                    crossAxisAlignment: WrapCrossAlignment.center,
                    spacing: 10,
                    runSpacing: 8,
                    children: [
                      Row(
                        mainAxisSize: MainAxisSize.min,
                        children: [
                          Icon(
                            status.lastError != null ? Icons.cloud_off_outlined : Icons.cloud_done_outlined,
                            color: status.lastError != null ? t.warning : t.accent,
                          ),
                          const SizedBox(width: 10),
                          Flexible(
                            child: Text(
                              syncSummary(status),
                              key: const Key('sync-summary'),
                              style: TextStyle(fontWeight: FontWeight.w600, color: t.text),
                            ),
                          ),
                        ],
                      ),
                      OutlinedButton.icon(
                        key: const Key('sync-now'),
                        onPressed: status.syncing ? null : () => _syncNow(context, ref),
                        icon: const Icon(Icons.sync, size: 16),
                        label: const Text('Sync now'),
                      ),
                    ],
                  ),
                  const SizedBox(height: 12),
                  _Row('Where', status.location ?? '', mono: true),
                  _Row('This device', status.deviceName),
                  _Row('Vault size', '$kb KB · ${status.pendingOps} change${status.pendingOps == 1 ? '' : 's'} waiting'),
                  if (status.recoveryHint != null) _Row('Recovery code starts with', status.recoveryHint!, mono: true),
                  if (status.warnings.isNotEmpty) ...[
                    const SizedBox(height: 10),
                    Text(
                      'Some changes from other devices could not be read yet, so they wait. Everything else synced, and these are tried again each time.',
                      key: const Key('sync-warnings'),
                      style: TextStyle(fontSize: 13, color: t.warning, height: 1.4),
                    ),
                    for (final w in status.warnings)
                      Padding(
                        padding: const EdgeInsets.only(top: 4),
                        child: Text(w, style: monoStyle(context, size: 11, color: t.muted)),
                      ),
                  ],
                ],
              ),
            ),
          ),
          const SizedBox(height: 16),
          Padding(
            padding: const EdgeInsets.only(left: 4, bottom: 6),
            child: Text('DEVICES', style: TextStyle(fontSize: 11, fontWeight: FontWeight.w600, letterSpacing: 0.8, color: t.muted)),
          ),
          Card(
            child: Column(
              children: [
                for (final d in status.devices)
                  ListTile(
                    leading: Icon(_platformIcon(d.platform), color: d.isThisDevice ? t.accent : t.muted),
                    title: Text(d.name),
                    subtitle: Text(
                      '${d.platform} · since ${DateTime.tryParse(d.enrolledAt)?.toLocal().toString().split(' ').first ?? d.enrolledAt}'
                      '${d.isThisDevice ? ' · this device' : ''}',
                    ),
                    trailing: d.isThisDevice
                        ? null
                        : IconButton(
                            tooltip: 'Remove device',
                            icon: const Icon(Icons.delete_outline),
                            onPressed: () => _remove(context, ref, d),
                          ),
                  ),
                ListTile(
                  leading: Icon(Icons.qr_code_2, color: t.muted),
                  title: const Text('Add another device'),
                  subtitle: const Text('Show a join code for the other device, or join there with the passphrase.'),
                  trailing: TextButton(onPressed: () => _showQr(context, ref), child: const Text('Show code')),
                ),
              ],
            ),
          ),
          const SizedBox(height: 16),
          Card(
            child: ListTile(
              leading: Icon(Icons.key_outlined, color: t.muted),
              title: const Text('Re-key the vault'),
              subtitle: const Text(
                'A new key, passphrase and recovery code. Do this if a device was lost, stolen or removed: with only the old key it cannot read anything new.',
              ),
              trailing: TextButton(
                key: const Key('sync-rekey'),
                onPressed: status.attention != null ? null : () => _rekey(context, ref),
                child: const Text('Re-key'),
              ),
            ),
          ),
          const SizedBox(height: 24),
          Align(
            alignment: Alignment.centerLeft,
            child: TextButton.icon(
              key: const Key('sync-disconnect'),
              style: TextButton.styleFrom(foregroundColor: t.danger),
              onPressed: () => _disconnect(context, ref),
              icon: const Icon(Icons.link_off, size: 18),
              label: const Text('Disconnect this device'),
            ),
          ),
        ],
      ),
    );
  }

  IconData _platformIcon(String platform) => switch (platform) {
        'android' || 'ios' => Icons.smartphone,
        _ => Icons.computer_outlined,
      };
}

/// When the vault itself needs the person: what happened, in the engine's
/// plain words, and the one thing that sets it right.
class AttentionCard extends ConsumerStatefulWidget {
  const AttentionCard({super.key, required this.attention, required this.message});

  final SyncAttention attention;
  final String message;

  @override
  ConsumerState<AttentionCard> createState() => _AttentionCardState();
}

class _AttentionCardState extends ConsumerState<AttentionCard> {
  final _pass = TextEditingController();
  final _code = TextEditingController();
  bool _useCode = false;
  bool _busy = false;
  String? _error;

  @override
  void dispose() {
    _pass.dispose();
    _code.dispose();
    super.dispose();
  }

  Future<void> _run(Future<void> Function() action) async {
    setState(() {
      _busy = true;
      _error = null;
    });
    try {
      await action();
    } catch (e) {
      if (mounted) setState(() => _error = e is String ? e : e.toString());
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _unlock() => _run(() async {
        await ref.read(engineProvider).syncUnlock(
              passphrase: _useCode ? null : _pass.text,
              recoveryCode: _useCode ? _code.text : null,
              // Only this card's own answer: never inferred from what a
              // sync finds while the person types.
              joinOtherVault: widget.attention == SyncAttention.differentVault,
            );
        if (!mounted) return;
        _pass.clear();
        _code.clear();
      });

  Future<void> _recreate() async {
    final passphrase = await showDialog<String>(
      context: context,
      builder: (_) => const _NewPassphraseDialog(
        keyPrefix: 'sync-recreate',
        title: 'Set up the vault again',
        body: 'Choose the passphrase that locks it from now on. It can be the one you used before. You get a new recovery code next.',
        action: 'Set up again',
      ),
    );
    if (passphrase == null || !mounted) return;
    // Held before waiting: this card goes as soon as the vault is back, and
    // the person may leave the screen, but the new code must still be shown.
    final engine = ref.read(engineProvider);
    final pending = ref.read(pendingRecoveryProvider.notifier);
    await _run(() async {
      // The new recovery code, shown by the screen above like a fresh setup.
      pending.set(await engine.syncRecreateVault(passphrase));
    });
  }

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final title = switch (widget.attention) {
      SyncAttention.updateNeeded => 'Promptly needs an update',
      SyncAttention.passphraseChanged => 'The vault passphrase or key changed',
      SyncAttention.vaultMissing => 'The vault folder is missing',
      SyncAttention.differentVault => 'A different vault is in the folder',
      SyncAttention.removed => 'This device was removed from the vault',
      SyncAttention.vaultKeyUnreadable => "This device can't read its vault key",
    };
    final asksForPassphrase = widget.attention == SyncAttention.passphraseChanged ||
        widget.attention == SyncAttention.differentVault ||
        widget.attention == SyncAttention.vaultKeyUnreadable;
    return Card(
      key: const Key('sync-attention'),
      shape: RoundedRectangleBorder(
        side: BorderSide(color: t.warning, width: 1.5),
        borderRadius: BorderRadius.circular(PromptlyTokens.panelRadius),
      ),
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Icon(Icons.pause_circle_outline, color: t.warning),
                const SizedBox(width: 10),
                Expanded(child: Text(title, style: TextStyle(fontWeight: FontWeight.w600, color: t.text))),
              ],
            ),
            const SizedBox(height: 8),
            Text(widget.message, style: TextStyle(color: t.muted, height: 1.45)),
            const SizedBox(height: 12),
            if (asksForPassphrase) ...[
              if (_useCode)
                TextField(
                  key: const Key('sync-unlock-code'),
                  controller: _code,
                  autocorrect: false,
                  smartDashesType: SmartDashesType.disabled,
                  smartQuotesType: SmartQuotesType.disabled,
                  style: monoStyle(context, size: 14),
                  decoration: const InputDecoration(
                    labelText: 'Recovery code',
                    hintText: 'XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX',
                  ),
                  onSubmitted: (_) => _unlock(),
                )
              else
                TextField(
                  key: const Key('sync-unlock-passphrase'),
                  controller: _pass,
                  obscureText: true,
                  decoration: InputDecoration(
                    labelText: switch (widget.attention) {
                      SyncAttention.passphraseChanged => 'New passphrase',
                      SyncAttention.vaultKeyUnreadable => 'Vault passphrase',
                      _ => 'Its passphrase',
                    },
                  ),
                  onSubmitted: (_) => _unlock(),
                ),
              TextButton(
                onPressed: () => setState(() => _useCode = !_useCode),
                child: Text(_useCode ? 'Use the passphrase instead' : 'Use a recovery code instead'),
              ),
              FilledButton(
                key: const Key('sync-unlock'),
                onPressed: _busy ? null : _unlock,
                child: Text(_busy
                    ? 'Unlocking…'
                    : widget.attention == SyncAttention.differentVault
                        ? 'Join this vault'
                        : 'Unlock and sync'),
              ),
            ],
            if (widget.attention == SyncAttention.vaultMissing) ...[
              Text(
                'Setting it up again writes the vault back from this device, locked with a passphrase you choose now. Your other devices then ask for that passphrase once.',
                style: TextStyle(fontSize: 12, color: t.muted, height: 1.4),
              ),
              const SizedBox(height: 10),
              FilledButton.icon(
                key: const Key('sync-recreate'),
                onPressed: _busy ? null : _recreate,
                icon: const Icon(Icons.restore, size: 18),
                label: Text(_busy ? 'Setting up…' : 'Set up the vault again here'),
              ),
            ],
            if (widget.attention == SyncAttention.removed)
              FilledButton.icon(
                key: const Key('sync-removed-disconnect'),
                onPressed: _busy
                    ? null
                    : () async {
                        setState(() => _busy = true);
                        try {
                          await ref.read(engineProvider).syncDisconnect();
                        } catch (e) {
                          if (mounted) setState(() => _error = e is String ? e : e.toString());
                        } finally {
                          if (mounted) setState(() => _busy = false);
                        }
                      },
                icon: const Icon(Icons.link_off, size: 18),
                label: const Text('Disconnect this device'),
              ),
            if (widget.attention == SyncAttention.updateNeeded)
              OutlinedButton.icon(
                key: const Key('sync-check-updates'),
                onPressed: () => context.go('/settings/about'),
                icon: const Icon(Icons.system_update_alt, size: 18),
                label: const Text('Check for updates'),
              ),
            if (_error != null) ...[
              const SizedBox(height: 10),
              Text(_error!, key: const Key('sync-attention-error'), style: TextStyle(color: t.danger, fontSize: 13)),
            ],
          ],
        ),
      ),
    );
  }
}

/// Asks twice for the passphrase that locks the vault from now on: when it
/// is set up again, or given a new key.
class _NewPassphraseDialog extends ConsumerStatefulWidget {
  const _NewPassphraseDialog({required this.keyPrefix, required this.title, required this.body, required this.action});

  final String keyPrefix;
  final String title;
  final String body;
  final String action;

  @override
  ConsumerState<_NewPassphraseDialog> createState() => _NewPassphraseDialogState();
}

class _NewPassphraseDialogState extends ConsumerState<_NewPassphraseDialog> {
  final _pass = TextEditingController();
  final _confirm = TextEditingController();
  String? _error;

  @override
  void dispose() {
    _pass.dispose();
    _confirm.dispose();
    super.dispose();
  }

  void _submit() {
    final check = ref.read(engineProvider).syncPassphraseCheck(_pass.text);
    if (!check.allowed) {
      setState(() => _error = check.advice);
    } else if (_pass.text != _confirm.text) {
      setState(() => _error = 'The two passphrases differ.');
    } else {
      Navigator.pop(context, _pass.text);
    }
  }

  @override
  Widget build(BuildContext context) {
    return AlertDialog(
      title: Text(widget.title),
      scrollable: true,
      content: SizedBox(
        width: 360,
        child: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text(widget.body, style: const TextStyle(height: 1.4)),
            const SizedBox(height: 12),
            TextField(
              key: Key('${widget.keyPrefix}-passphrase'),
              controller: _pass,
              obscureText: true,
              autofocus: true,
              decoration: const InputDecoration(labelText: 'Passphrase'),
            ),
            PassphraseMeter(controller: _pass),
            const SizedBox(height: 8),
            TextField(
              key: Key('${widget.keyPrefix}-confirm'),
              controller: _confirm,
              obscureText: true,
              decoration: const InputDecoration(labelText: 'Again'),
              onSubmitted: (_) => _submit(),
            ),
            if (_error != null) ...[
              const SizedBox(height: 8),
              Text(_error!, style: TextStyle(color: context.tokens.danger, fontSize: 13)),
            ],
          ],
        ),
      ),
      actions: [
        TextButton(onPressed: () => Navigator.pop(context), child: const Text('Cancel')),
        FilledButton(
          key: Key('${widget.keyPrefix}-confirm-button'),
          onPressed: _submit,
          child: Text(widget.action),
        ),
      ],
    );
  }
}

/// Under a new passphrase as it is typed: four bars, a word for how hard
/// it would be to guess, and what would make it better. The engine judges
/// it, so the meter and the refusal agree.
class PassphraseMeter extends ConsumerWidget {
  const PassphraseMeter({super.key, required this.controller});

  final TextEditingController controller;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final t = context.tokens;
    return ValueListenableBuilder<TextEditingValue>(
      valueListenable: controller,
      builder: (context, value, _) {
        if (value.text.isEmpty) return const SizedBox.shrink();
        final check = ref.watch(engineProvider).syncPassphraseCheck(value.text);
        final (word, color) = switch (check.level) {
          0 => ('Too easy to guess', t.danger),
          1 => ('Weak', t.warning),
          2 => ('Good', t.accent),
          _ => ('Strong', t.accent),
        };
        return Semantics(
          key: const Key('passphrase-meter'),
          liveRegion: true,
          label: 'Passphrase strength: $word. ${check.advice}',
          excludeSemantics: true,
          child: Padding(
            padding: const EdgeInsets.only(top: 8),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Row(
                  children: [
                    for (var i = 0; i < 4; i++) ...[
                      if (i > 0) const SizedBox(width: 4),
                      Expanded(
                        child: Container(
                          height: 4,
                          decoration: BoxDecoration(
                            color: i <= check.level ? color : t.border,
                            borderRadius: BorderRadius.circular(2),
                          ),
                        ),
                      ),
                    ],
                  ],
                ),
                const SizedBox(height: 6),
                Text.rich(
                  key: const Key('passphrase-advice'),
                  TextSpan(
                    children: [
                      TextSpan(text: '$word. ', style: TextStyle(color: color, fontWeight: FontWeight.w600)),
                      TextSpan(text: check.advice),
                    ],
                  ),
                  style: TextStyle(fontSize: 13, color: t.muted, height: 1.4),
                ),
              ],
            ),
          ),
        );
      },
    );
  }
}

class _Row extends StatelessWidget {
  const _Row(this.label, this.value, {this.mono = false});
  final String label;
  final String value;
  final bool mono;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Padding(
      padding: const EdgeInsets.only(top: 6),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          SizedBox(width: 180, child: Text(label, style: TextStyle(fontSize: 13, color: t.muted))),
          Expanded(
            child: Text(
              value,
              style: mono ? monoStyle(context, size: 13, color: t.text) : TextStyle(fontSize: 13, color: t.text),
            ),
          ),
        ],
      ),
    );
  }
}
