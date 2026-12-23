import 'dart:io' show exit;

import 'package:material_ui/material_ui.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:go_router/go_router.dart';

import '../hosts/models.dart';
import '../hosts/repositories.dart';
import '../sessions/forwards_sheet.dart';
import '../sessions/session_manager.dart';
import '../sessions/snippets_drawer.dart';
import '../lock/app_lock.dart';
import '../settings/settings_providers.dart';
import '../shell/shell_scaffold.dart';
import '../snippets/run_snippet.dart' show liveSessions;
import '../terminal/paste_guard.dart';
import 'workspace.dart';

/// What the menu bar, the command palette and the shortcuts can do. One
/// place, so the three agree.
class DesktopActions {
  DesktopActions(this.context, this.ref);

  final BuildContext context;
  final WidgetRef ref;

  WorkspaceNotifier get _ws => ref.read(workspaceProvider.notifier);
  SessionManager get _sessions => ref.read(sessionManagerProvider.notifier);

  /// The session the menus and shortcuts are for: the one in the focused
  /// pane, or in a narrow window (a Mac's menus are there too) the one that
  /// fills it.
  SessionEntry? get focused {
    if (ShellScaffold.isDesktopLayout(context)) return ref.read(focusedSessionProvider);
    final id = int.tryParse(RegExp(r'^/sessions/(\d+)').firstMatch(_path)?.group(1) ?? '');
    return id == null ? null : _sessions.byId(id);
  }

  String get _path => GoRouter.of(context).routerDelegate.currentConfiguration.uri.path;

  void newTab() {
    _ws.newTab();
    context.go('/sessions');
  }

  void newLocalShell() {
    final theme = terminalThemeFor(ref, context);
    final entry = _sessions.openLocalShell(theme: theme);
    context.go('/sessions/${entry.id}');
  }

  /// Connect to a saved host and show it.
  void connect(Host host) {
    final theme = terminalThemeFor(ref, context);
    final entry = _sessions.connectHost(host, theme: theme);
    context.go('/sessions/${entry.id}');
  }

  /// Connect into one particular pane.
  void connectInto(int leafId, Host host) {
    final theme = terminalThemeFor(ref, context);
    final entry = _sessions.connectHost(host, theme: theme);
    _ws.attachSession(leafId, entry.id);
    context.go('/sessions');
  }

  void localShellInto(int leafId) {
    final theme = terminalThemeFor(ref, context);
    final entry = _sessions.openLocalShell(theme: theme);
    _ws.attachSession(leafId, entry.id);
    context.go('/sessions');
  }

  void closePane() {
    if (!_show()) return;
    ShellScaffold.isDesktopLayout(context) ? _ws.closeFocusedPane() : closeSession();
  }

  void splitRight() => _ws.split(Axis.horizontal);
  void splitDown() => _ws.split(Axis.vertical);
  void nextTab() => _ws.nextTab();
  void previousTab() => _ws.previousTab();
  void selectTab(int index) => _ws.selectTab(index);
  void toggleHostsPanel() => _ws.toggleHostsPanel();
  void focus(PaneDirection d) => _ws.focusNeighbour(d);

  void find() => ref.read(findRequestProvider.notifier).request();

  /// The focused session while its terminal can be seen. The menus and
  /// shortcuts work on every screen, and must not reach into a terminal
  /// behind the one shown.
  SessionEntry? get onScreen => _onSessions && !_covered ? focused : null;

  /// The Sessions tab is showing its terminals.
  bool get _onSessions => RegExp(r'^/sessions(/\d+)?$').hasMatch(_path);

  /// A dialog or sheet is over the screen. One opened from the session
  /// itself is on the tab's own navigator.
  bool get _covered => !(ModalRoute.isCurrentOf(context) ?? true) || sessionsCovered;

  /// Whether the terminals can be seen, for what must not be done to one
  /// unseen. From another screen this goes to them instead, so doing it
  /// again does it.
  bool _show() {
    if (_covered) return false;
    if (_onSessions) return true;
    context.go('/sessions');
    return false;
  }

  /// Hands [intent] to the text field being typed in. False when the focus
  /// is somewhere else.
  bool _toTextField(Intent intent) {
    final focus = primaryFocus?.context;
    if (focus?.findAncestorStateOfType<EditableTextState>() == null) return false;
    Actions.maybeInvoke(focus!, intent);
    return true;
  }

  Future<void> copy() async {
    if (_toTextField(CopySelectionTextIntent.copy)) return;
    final text = onScreen?.controller?.selectionText();
    if (text != null && text.isNotEmpty) await Clipboard.setData(ClipboardData(text: text));
  }

  Future<void> paste() async {
    if (_toTextField(const PasteTextIntent(SelectionChangedCause.keyboard))) return;
    final c = onScreen?.controller;
    if (c == null) return;
    final data = await Clipboard.getData(Clipboard.kTextPlain);
    var text = data?.text;
    if (text == null || text.isEmpty || !context.mounted) return;
    text = await confirmPaste(context, text, warn: ref.read(pasteWarningProvider));
    if (text != null && text.isNotEmpty) c.paste(text);
  }

  void zoomIn() => focused?.controller?.setFontSize((focused?.controller?.fontSize ?? 14) + 1);
  void zoomOut() => focused?.controller?.setFontSize((focused?.controller?.fontSize ?? 14) - 1);
  void zoomReset() => focused?.controller?.setFontSize(14);

  void reconnect() {
    final e = focused;
    if (e != null && !e.isLocal) _sessions.reconnectNow(e.id);
  }

  void closeSession() {
    if (!_show()) return;
    final e = focused;
    if (e != null) _sessions.close(e.id);
  }

  void forwards() {
    final e = focused;
    final c = e?.controller;
    if (c != null) showForwardsSheet(context, ref, c.id);
  }

  void snippets() {
    final e = focused;
    if (e == null) return;
    // From another screen, show first which session it is.
    if (onScreen == null) context.go('/sessions');
    showSnippetsDrawer(context, ref, e);
  }

  void files() {
    final e = focused;
    if (e != null && !e.isLocal && e.controller != null) context.go('/sessions/${e.id}/files');
  }

  /// Quit, asking first when that would end live sessions. Not while the
  /// app is locked: the lock would hide the question.
  Future<void> quit() async {
    if (_asking) return;
    final live = liveSessions(ref).length;
    if (live > 0 && !ref.read(appLockProvider).shut) {
      _asking = true;
      final sure = await showDialog<bool>(
        context: context,
        builder: (ctx) => AlertDialog(
          title: const Text('Quit Promptly?'),
          content: Text(
            live == 1 ? 'One session is still open. Quitting ends it.' : '$live sessions are still open. Quitting ends them.',
          ),
          actions: [
            TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('Cancel')),
            FilledButton(
              key: const Key('quit-go'),
              autofocus: true,
              onPressed: () => Navigator.pop(ctx, true),
              child: const Text('Quit'),
            ),
          ],
        ),
      ).whenComplete(() => _asking = false);
      if (sure != true || !context.mounted) return;
    }
    for (final e in ref.read(sessionManagerProvider)) {
      _sessions.close(e.id);
    }
    exitApp();
  }

  /// The question is up. Each menu bar has its own [DesktopActions].
  static bool _asking = false;

  /// Ends the app; a test puts something else here.
  @visibleForTesting
  static void Function() exitApp = _exit;
  static void _exit() => exit(0);

  /// Every saved host, for the palette and the panel.
  List<Host> get hosts => ref.read(hostsProvider);
}
