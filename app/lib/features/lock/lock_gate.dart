import 'dart:async';
import 'dart:io' show Platform;

import 'package:flutter/foundation.dart' show kIsWeb;
import 'package:material_ui/material_ui.dart' hide LockState;
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../../core/theme/theme.dart';
import '../../core/theme/tokens.dart';
import 'app_lock.dart';

/// Sits over the whole app: the lock screen while locked, the app passcode
/// prompt when one is asked for, and the watch on the app leaving and
/// coming back that decides when to lock.
class LockGate extends ConsumerStatefulWidget {
  const LockGate({super.key, required this.child});

  final Widget child;

  @override
  ConsumerState<LockGate> createState() => _LockGateState();
}

class _LockGateState extends ConsumerState<LockGate> with WidgetsBindingObserver {
  /// What had the keyboard when the app was shut away, given it back after.
  FocusNode? _hadFocus;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    _hideFromRecents(ref.read(appLockProvider).settings.appLock);
  }

  static const _privacy = MethodChannel('dev.promptly/privacy');

  /// Android also keeps no picture of the app for its recent apps screen
  /// while the app lock is on; the cover can come too late for that.
  void _hideFromRecents(bool hide) {
    if (kIsWeb || !Platform.isAndroid) return;
    _privacy.invokeMethod<void>('hideFromRecents', hide).catchError((_) {});
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    super.dispose();
  }

  /// The last lifecycle state, to tell going away from coming back: both
  /// pass through hidden.
  AppLifecycleState? _last;

  @override
  void didChangeAppLifecycleState(AppLifecycleState s) {
    final lock = ref.read(appLockProvider.notifier);
    final last = _last;
    _last = s;
    final cover = _phone && ref.read(appLockProvider).settings.appLock && s != AppLifecycleState.resumed;
    if (cover != _covered) setState(() => _covered = cover);
    switch (s) {
      case AppLifecycleState.hidden:
        if (last != AppLifecycleState.paused) lock.wentAway();
      case AppLifecycleState.paused:
        lock.wentAway();
      case AppLifecycleState.resumed:
        lock.cameBack();
      case AppLifecycleState.inactive:
      case AppLifecycleState.detached:
        break;
    }
  }

  /// The app is shut away while locked, and while the passcode is asked
  /// for, so no key press, paste or soft keyboard input reaches it.
  static bool _shut(LockState s) => s.shut;

  /// On a phone with the app lock on, the app is covered whenever it is
  /// not in front, so the picture the app switcher keeps of it shows
  /// nothing. Computers report a window that merely lost focus the same
  /// way, so they are left alone.
  bool _covered = false;

  static bool get _phone => !kIsWeb && (Platform.isAndroid || Platform.isIOS);

  void _onShut(bool? was, bool now) {
    if (now == (was ?? false)) return;
    if (now) {
      final focus = FocusManager.instance.primaryFocus;
      _hadFocus = focus?.context == null ? null : focus;
      // Losing focus also closes a terminal's soft keyboard connection.
      focus?.unfocus();
    } else {
      final back = _hadFocus;
      _hadFocus = null;
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (back != null && back.context != null && back.canRequestFocus) back.requestFocus();
      });
    }
  }

  @override
  Widget build(BuildContext context) {
    ref.listen(appLockProvider.select(_shut), _onShut);
    ref.listen(appLockProvider.select((s) => s.settings.appLock), (_, on) => _hideFromRecents(on));
    final state = ref.watch(appLockProvider);
    final request = state.passcodeRequest;
    final shut = _shut(state);
    return Stack(
      children: [
        // Locked, the app underneath is not shown, and nothing in it can
        // take focus: Offstage alone hides it but leaves it the keyboard.
        Offstage(
          offstage: state.locked,
          child: ExcludeFocus(
            excluding: shut,
            child: TickerMode(enabled: !state.locked, child: widget.child),
          ),
        ),
        // Shut from the start, before anyone knows whether a check works.
        if (state.locked) const _LockScreen(),
        // Above the app's navigator, so it brings its own overlay for the
        // text field.
        if (request != null)
          Overlay(
            key: ObjectKey(request),
            initialEntries: [OverlayEntry(builder: (_) => _PasscodePrompt(request: request))],
          ),
        if (_covered && !state.locked) const _Cover(),
      ],
    );
  }
}

/// What the app switcher sees of a locked-down app: its colour and a lock.
class _Cover extends StatelessWidget {
  const _Cover();

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Positioned.fill(
      key: const Key('privacy-cover'),
      child: ColoredBox(
        color: t.background,
        child: Center(child: Icon(Icons.lock_outline, size: 48, color: t.accent)),
      ),
    );
  }
}

class _LockScreen extends ConsumerStatefulWidget {
  const _LockScreen();

  @override
  ConsumerState<_LockScreen> createState() => _LockScreenState();
}

class _LockScreenState extends ConsumerState<_LockScreen> {
  @override
  void initState() {
    super.initState();
    // Ask straight away; the button is for after a cancel.
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (mounted) ref.read(appLockProvider.notifier).unlockApp();
    });
  }

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final state = ref.watch(appLockProvider);
    final noCheck = state.systemAvailable == false && state.settings.passcodeHash == null;
    return Material(
      color: t.background,
      child: SafeArea(
        child: Center(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(Icons.lock_outline, size: 48, color: t.accent),
              const SizedBox(height: 16),
              Text('Promptly is locked', style: TextStyle(fontSize: 20, fontWeight: FontWeight.w600, color: t.text)),
              if (noCheck) ...[
                const SizedBox(height: 12),
                ConstrainedBox(
                  constraints: const BoxConstraints(maxWidth: 360),
                  child: Text(
                    'Promptly cannot find a fingerprint, face or PIN check on this device right now. '
                    'Turn on a screen lock in the device settings, then tap Unlock.',
                    key: const Key('no-check'),
                    textAlign: TextAlign.center,
                    style: TextStyle(color: t.muted, height: 1.4),
                  ),
                ),
              ],
              const SizedBox(height: 20),
              FilledButton.icon(
                key: const Key('unlock-app'),
                autofocus: true,
                onPressed: () => ref.read(appLockProvider.notifier).unlockApp(),
                icon: const Icon(Icons.lock_open),
                label: const Text('Unlock'),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

class _PasscodePrompt extends ConsumerStatefulWidget {
  const _PasscodePrompt({required this.request});

  final PasscodeRequest request;

  @override
  ConsumerState<_PasscodePrompt> createState() => _PasscodePromptState();
}

class _PasscodePromptState extends ConsumerState<_PasscodePrompt> {
  final _controller = TextEditingController();
  bool _wrong = false;
  bool _busy = false;

  /// Too many wrong ones: no passcode is taken until this has passed.
  Duration _wait = Duration.zero;
  Timer? _tick;

  @override
  void initState() {
    super.initState();
    _checkWait();
  }

  @override
  void dispose() {
    _tick?.cancel();
    _controller.dispose();
    super.dispose();
  }

  void _checkWait() {
    _wait = ref.read(appLockProvider.notifier).passcodeWait;
    _tick?.cancel();
    if (_wait > Duration.zero) {
      _tick = Timer(const Duration(seconds: 1), () => setState(_checkWait));
    }
  }

  String? get _problem {
    if (_wait == Duration.zero) return _wrong ? 'That is not the passcode.' : null;
    final seconds = (_wait.inMilliseconds / 1000).ceil();
    final minutes = (seconds / 60).ceil();
    final time = seconds < 60 ? '$seconds second${seconds == 1 ? '' : 's'}' : '$minutes minute${minutes == 1 ? '' : 's'}';
    return 'Too many wrong passcodes. Try again in $time.';
  }

  Future<void> _submit() async {
    if (_busy || _wait > Duration.zero) return;
    setState(() => _busy = true);
    final ok = await ref.read(appLockProvider.notifier).submitPasscode(_controller.text);
    if (!mounted) return;
    setState(() {
      _busy = false;
      _wrong = !ok;
      if (!ok) _controller.clear();
      _checkWait();
    });
  }

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Material(
      color: Colors.black.withValues(alpha: 0.55),
      child: Center(
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 380),
          child: Card(
            margin: const EdgeInsets.all(24),
            child: Padding(
              padding: const EdgeInsets.all(20),
              child: Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  Text(widget.request.reason, style: TextStyle(fontSize: 17, fontWeight: FontWeight.w600, color: t.text)),
                  const SizedBox(height: 12),
                  TextField(
                    key: const Key('app-passcode'),
                    controller: _controller,
                    autofocus: true,
                    obscureText: true,
                    style: monoStyle(context, size: 15),
                    onSubmitted: (_) => _submit(),
                    decoration: InputDecoration(
                      labelText: 'App passcode',
                      errorText: _problem,
                      errorMaxLines: 2,
                    ),
                  ),
                  const SizedBox(height: 16),
                  Row(
                    mainAxisAlignment: MainAxisAlignment.end,
                    children: [
                      TextButton(
                        onPressed: () => ref.read(appLockProvider.notifier).cancelPasscode(),
                        child: const Text('Cancel'),
                      ),
                      const SizedBox(width: 8),
                      FilledButton(
                        key: const Key('app-passcode-ok'),
                        onPressed: _busy || _wait > Duration.zero ? null : _submit,
                        child: const Text('Unlock'),
                      ),
                    ],
                  ),
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }
}

