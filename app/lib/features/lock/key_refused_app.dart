import 'package:material_ui/material_ui.dart';

import '../../core/device_key.dart';
import '../../core/theme/theme.dart';
import '../../core/theme/tokens.dart';
import '../shell/empty_state.dart';

/// Shown instead of the app when the system's secure storage would not give
/// up the device key, so the saved hosts, passwords and keys can't be
/// opened. Nothing is lost: the key can be asked for again, or the app
/// started without them. Once asking again hasn't helped, it can also start
/// over, for a key that is gone for good.
class KeyRefusedApp extends StatefulWidget {
  const KeyRefusedApp({super.key, required this.tryAgain, required this.startOver, required this.onDone});

  final Future<DeviceKey> Function() tryAgain;

  /// Put what the lost key encrypted aside and make a new key.
  final Future<DeviceKey> Function() startOver;

  /// Start the app with this: the key, or [DeviceKeyRefused] to go on
  /// without it.
  final void Function(DeviceKey) onDone;

  @override
  State<KeyRefusedApp> createState() => _KeyRefusedAppState();
}

class _KeyRefusedAppState extends State<KeyRefusedApp> {
  bool _asking = false;
  bool _refusedAgain = false;
  String? _notStartedOver;

  Future<void> _tryAgain() async {
    setState(() {
      _asking = true;
      _notStartedOver = null;
    });
    final key = await widget.tryAgain();
    if (!mounted) return;
    if (key is! DeviceKeyRefused) return widget.onDone(key);
    setState(() {
      _asking = false;
      _refusedAgain = true;
    });
  }

  Future<void> _startOver(BuildContext context) async {
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        scrollable: true,
        title: const Text('Start over?'),
        content: const Text(
          'Promptly starts empty, with a new key. The hosts, passwords and keys saved on this device stay in its '
          'data folder, but nothing can open them any more, even if the old key comes back.\n\n'
          'If you use sync, you can join your vault again and get everything back.',
        ),
        actions: [
          TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('Cancel')),
          FilledButton(
            key: const Key('key-start-over-ok'),
            style: FilledButton.styleFrom(backgroundColor: ctx.tokens.danger),
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('Start over'),
          ),
        ],
      ),
    );
    if (ok != true || !mounted) return;
    setState(() {
      _asking = true;
      _notStartedOver = null;
    });
    String problem;
    try {
      final key = await widget.startOver();
      if (!mounted) return;
      if (key is! DeviceKeyRefused) return widget.onDone(key);
      problem = "Your system's secure storage doesn't take a new key either.";
    } catch (e) {
      if (!mounted) return;
      problem = '$e';
    }
    setState(() {
      _asking = false;
      _notStartedOver = "Promptly couldn't start over: $problem";
    });
  }

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'Promptly',
      debugShowCheckedModeBanner: false,
      theme: buildPromptlyTheme(Brightness.light),
      darkTheme: buildPromptlyTheme(Brightness.dark),
      home: Scaffold(
        body: SafeArea(
          child: EmptyState(
            icon: Icons.lock_outline,
            title: "Promptly can't open your saved data",
            message: _notStartedOver ??
                (_refusedAgain
                    ? "Your system's secure storage still doesn't give out the key. Nothing has been deleted. "
                        'Restart this device, then open Promptly again. If the storage was reset, the key is gone '
                        'for good, and you can start over.'
                    : "The key to it is in your system's secure storage, which didn't give it out. Nothing has been "
                        'deleted. If you were asked to unlock the storage or to allow Promptly, try again and accept.'),
            action: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                FilledButton(
                  key: const Key('key-try-again'),
                  autofocus: true,
                  onPressed: _asking ? null : _tryAgain,
                  child: const Text('Try again'),
                ),
                const SizedBox(height: 20),
                TextButton(
                  key: const Key('key-continue'),
                  onPressed: _asking ? null : () => widget.onDone(const DeviceKeyRefused()),
                  child: const Text('Continue without it'),
                ),
                const SizedBox(height: 4),
                Builder(
                  builder: (context) => Text(
                    'Your hosts, passwords and keys will be missing, and anything you add is lost when Promptly closes.',
                    textAlign: TextAlign.center,
                    style: TextStyle(fontSize: 12.5, height: 1.4, color: context.tokens.muted),
                  ),
                ),
                if (_refusedAgain) ...[
                  const SizedBox(height: 16),
                  Builder(
                    builder: (context) => TextButton(
                      key: const Key('key-start-over'),
                      style: TextButton.styleFrom(foregroundColor: context.tokens.danger),
                      onPressed: _asking ? null : () => _startOver(context),
                      child: const Text('Start over'),
                    ),
                  ),
                ],
              ],
            ),
          ),
        ),
      ),
    );
  }
}
