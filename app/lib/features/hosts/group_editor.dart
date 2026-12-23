import 'package:material_ui/material_ui.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../../core/engine/records.dart';
import '../../core/theme/theme.dart';
import '../../core/theme/tokens.dart';
import 'host_colors.dart';
import 'models.dart';
import 'repositories.dart';

/// Edit a group: its name and colour, and the defaults its hosts inherit
/// when they leave a field blank. With [isNew] the group is made on Save.
/// Returns the group as saved, or null when nothing was.
Future<Group?> showGroupEditor(BuildContext context, WidgetRef ref, Group group, {bool isNew = false}) {
  return showDialog<Group>(
    context: context,
    builder: (ctx) => _GroupEditor(group: group, isNew: isNew),
  );
}

class _GroupEditor extends ConsumerStatefulWidget {
  const _GroupEditor({required this.group, required this.isNew});

  final Group group;
  final bool isNew;

  @override
  ConsumerState<_GroupEditor> createState() => _GroupEditorState();
}

class _GroupEditorState extends ConsumerState<_GroupEditor> {
  late final TextEditingController _label = TextEditingController(text: widget.group.label);
  late final TextEditingController _user =
      TextEditingController(text: widget.group.defaults['username'] as String? ?? '');
  late final TextEditingController _port =
      TextEditingController(text: (widget.group.defaults['port'] as num?)?.toInt().toString() ?? '');
  late String? _color = widget.group.color;
  late String? _identityId = widget.group.defaults['identity_id'] as String?;
  late String? _jumpHostId = widget.group.defaults['jump_host_id'] as String?;
  String? _portError;
  String? _labelError;
  String? _error;

  @override
  void dispose() {
    _label.dispose();
    _user.dispose();
    _port.dispose();
    super.dispose();
  }

  void _save() {
    if (widget.isNew && _label.text.trim().isEmpty) {
      setState(() => _labelError = 'Give the group a name.');
      return;
    }
    final portText = _port.text.trim();
    final port = int.tryParse(portText);
    if (portText.isNotEmpty && (port == null || port < 1 || port > 65535)) {
      setState(() => _portError = '1 to 65535, or blank');
      return;
    }
    final defaults = Map<String, dynamic>.from(widget.group.defaults);
    if (port == null) {
      defaults.remove('port');
    } else {
      defaults['port'] = port;
    }
    if (_jumpHostId == null) {
      defaults.remove('jump_host_id');
    } else {
      defaults['jump_host_id'] = _jumpHostId;
    }
    final user = _user.text.trim();
    if (user.isEmpty) {
      defaults.remove('username');
    } else {
      defaults['username'] = user;
    }
    if (_identityId == null) {
      defaults.remove('identity_id');
    } else {
      defaults['identity_id'] = _identityId;
    }
    final edited = Group(
      id: widget.group.id,
      label: _label.text.trim().isEmpty ? widget.group.label : _label.text.trim(),
      parentId: widget.group.parentId,
      color: _color,
      defaults: defaults,
    );
    final groups = ref.read(groupsProvider.notifier);
    final Group saved;
    try {
      // Sync may have changed it while this was open: what was not touched
      // here stays as it is now.
      saved = groups.save(
        Group.fromJson(
          mergeEdit(
            opened: widget.group.toJson(),
            edited: edited.toJson(),
            now: groups.current(widget.group.id)?.toJson(),
            deep: const {'defaults'},
          ),
        ),
      );
    } catch (e) {
      setState(() => _error = 'Could not save the group: $e');
      return;
    }
    ref.invalidate(hostsProvider);
    Navigator.pop(context, saved);
  }

  Future<void> _delete() async {
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text('Delete ${widget.group.label}?'),
        content: const Text('Its hosts stay, under Other.'),
        actions: [
          TextButton(onPressed: () => Navigator.pop(ctx, false), child: const Text('Cancel')),
          FilledButton(onPressed: () => Navigator.pop(ctx, true), child: const Text('Delete')),
        ],
      ),
    );
    if (ok != true || !mounted) return;
    try {
      ref.read(hostsProvider.notifier).emptyGroup(widget.group.id);
      ref.read(groupsProvider.notifier).delete(widget.group.id);
    } catch (e) {
      setState(() => _error = 'Could not delete the group: $e');
      return;
    }
    Navigator.pop(context);
  }

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final identities = ref.watch(identitiesProvider);
    // A host in this group can't be the group's own way in.
    final jumpHosts = [for (final h in ref.watch(hostsProvider)) if (h.groupId != widget.group.id) h];
    final brightness = Theme.of(context).brightness;
    return AlertDialog(
      title: Text(widget.isNew ? 'New group' : 'Group'),
      scrollable: true,
      content: SizedBox(
        width: 460,
        child: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            TextField(
              key: const Key('group-label'),
              controller: _label,
              autofocus: widget.isNew,
              decoration: InputDecoration(
                labelText: 'Name',
                hintText: 'Production, Homelab, Clients…',
                errorText: _labelError,
              ),
            ),
            const SizedBox(height: 12),
            Text('Colour', style: TextStyle(fontSize: 12, fontWeight: FontWeight.w600, color: t.muted)),
            const SizedBox(height: 6),
            Wrap(
              spacing: 8,
              children: [
                for (final name in hostColorNames)
                  InkWell(
                    onTap: () => setState(() => _color = name),
                    borderRadius: BorderRadius.circular(8),
                    child: Container(
                      width: 28,
                      height: 28,
                      decoration: BoxDecoration(
                        color: hostColor(name, brightness).withValues(alpha: 0.25),
                        borderRadius: BorderRadius.circular(8),
                        border: Border.all(color: _color == name ? hostColor(name, brightness) : Colors.transparent, width: 2),
                      ),
                      child: Center(
                        child: Container(
                          width: 10,
                          height: 10,
                          decoration: BoxDecoration(color: hostColor(name, brightness), shape: BoxShape.circle),
                        ),
                      ),
                    ),
                  ),
              ],
            ),
            const SizedBox(height: 16),
            Text('DEFAULTS FOR ITS HOSTS', style: TextStyle(fontSize: 11, fontWeight: FontWeight.w600, letterSpacing: 0.8, color: t.muted)),
            const SizedBox(height: 4),
            Text(
              'Used when a host leaves the field blank: the key for hosts set to Agent or Ask each time, the jump host for hosts without one.',
              style: TextStyle(fontSize: 12, color: t.muted),
            ),
            const SizedBox(height: 8),
            TextField(
              key: const Key('group-user'),
              controller: _user,
              autocorrect: false,
              smartDashesType: SmartDashesType.disabled,
              smartQuotesType: SmartQuotesType.disabled,
              style: monoStyle(context, size: 13),
              decoration: const InputDecoration(labelText: 'User'),
            ),
            const SizedBox(height: 12),
            TextField(
              key: const Key('group-port'),
              controller: _port,
              keyboardType: TextInputType.number,
              style: monoStyle(context, size: 13),
              decoration: InputDecoration(
                labelText: 'Port',
                hintText: '22',
                helperText: 'For hosts left on port 22.',
                errorText: _portError,
              ),
            ),
            const SizedBox(height: 12),
            DropdownButtonFormField<String?>(
              key: const Key('group-key'),
              initialValue: identities.any((i) => i.id == _identityId) ? _identityId : null,
              isExpanded: true,
              decoration: const InputDecoration(labelText: 'Key'),
              items: [
                const DropdownMenuItem<String?>(value: null, child: Text('None')),
                for (final i in identities)
                  DropdownMenuItem<String?>(value: i.id, child: Text(i.label, overflow: TextOverflow.ellipsis)),
              ],
              onChanged: (v) => setState(() => _identityId = v),
            ),
            const SizedBox(height: 12),
            DropdownButtonFormField<String?>(
              key: const Key('group-jump'),
              initialValue: jumpHosts.any((h) => h.id == _jumpHostId) ? _jumpHostId : null,
              isExpanded: true,
              decoration: const InputDecoration(labelText: 'Jump host'),
              items: [
                const DropdownMenuItem<String?>(value: null, child: Text('None, connect directly')),
                for (final h in jumpHosts)
                  DropdownMenuItem<String?>(value: h.id, child: Text(h.label, overflow: TextOverflow.ellipsis)),
              ],
              onChanged: (v) => setState(() => _jumpHostId = v),
            ),
            if (!widget.isNew) ...[
              const SizedBox(height: 16),
              Align(
                alignment: Alignment.centerLeft,
                child: TextButton.icon(
                  key: const Key('group-delete'),
                  style: TextButton.styleFrom(foregroundColor: t.danger),
                  onPressed: _delete,
                  icon: const Icon(Icons.delete_outline),
                  label: const Text('Delete group'),
                ),
              ),
            ],
            if (_error != null) ...[
              const SizedBox(height: 12),
              Text(_error!, style: TextStyle(color: t.danger)),
            ],
          ],
        ),
      ),
      actions: [
        TextButton(onPressed: () => Navigator.pop(context), child: const Text('Cancel')),
        FilledButton(key: const Key('group-save'), onPressed: _save, child: const Text('Save')),
      ],
    );
  }
}
