import 'package:material_ui/material_ui.dart';

import '../../core/device_key.dart';
import '../../core/theme/theme.dart';
import '../../core/theme/tokens.dart';
import '../shell/empty_state.dart';

/// Shown instead of the app when the system's secure storage would not give
/// up the device key, so the saved hosts, passwords and keys can't be
/// opened. Nothing is lost: the key can be asked for again, or the app
/// started without them.
class KeyRefusedApp extends StatefulWidget {
  const KeyRefusedApp({super.key, required this.tryAgain, required this.onDone});

  final Future<DeviceKey> Function() tryAgain;

  /// Start the app with this: the key, or [DeviceKeyRefused] to go on
  /// without it.
  final void Function(DeviceKey) onDone;

  @override
  State<KeyRefusedApp> createState() => _KeyRefusedAppState();
}

class _KeyRefusedAppState extends State<KeyRefusedApp> {
  bool _asking = false;
  bool _refusedAgain = false;

  Future<void> _tryAgain() async {
    setState(() => _asking = true);
    final key = await widget.tryAgain();
    if (!mounted) return;
    if (key is! DeviceKeyRefused) return widget.onDone(key);
    setState(() {
      _asking = false;
      _refusedAgain = true;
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
            message: _refusedAgain
                ? "Your system's secure storage still doesn't give out the key. Nothing has been deleted. "
                    'Restart this device, then open Promptly again.'
                : "The key to it is in your system's secure storage, which didn't give it out. Nothing has been "
                    'deleted. If you were asked to unlock the storage or to allow Promptly, try again and accept.',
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
              ],
            ),
          ),
        ),
      ),
    );
  }
}
