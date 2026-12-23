import 'dart:convert';

import 'engine.dart';

/// Decode a collection's records, leaving out any that cannot be read, so
/// one damaged record never empties a whole list. A record whose JSON has
/// no id takes the one the store keeps it under.
List<T> decodeRecords<T>(Iterable<StoreRecord> records, T Function(Map<String, dynamic>) fromJson) {
  final out = <T>[];
  for (final r in records) {
    try {
      out.add(_decode(r, fromJson));
    } catch (_) {
      // Unreadable: skipped, and the rest still show.
    }
  }
  return out;
}

T _decode<T>(StoreRecord r, T Function(Map<String, dynamic>) fromJson) {
  final json = jsonDecode(r.json) as Map<String, dynamic>;
  json['id'] ??= r.id;
  return fromJson(json);
}

/// One record as the store holds it now, or null when it has gone. A list
/// on screen is read again only after a sync run ends, so what is about to
/// be saved over is read here instead. Throws when it can't be read: that
/// is no reason to take it for gone.
T? readRecord<T>(Engine engine, String collection, String id, T Function(Map<String, dynamic>) fromJson) {
  final r = engine.recordGet(collection, id);
  return r == null ? null : _decode(r, fromJson);
}

/// What to save from a form that may have been open while sync brought in
/// changes to the same record: what the form changed since it [opened], and
/// everything else as it is [now]. A record that has gone from this device
/// is saved whole.
///
/// The fields named in [deep] hold a map, whose entries are each taken the
/// same way.
Map<String, dynamic> mergeEdit({
  required Map<String, dynamic> opened,
  required Map<String, dynamic> edited,
  required Map<String, dynamic>? now,
  Set<String> deep = const {},
}) {
  if (now == null) return edited;
  final out = Map<String, dynamic>.from(now);
  for (final key in {...opened.keys, ...edited.keys}) {
    final before = opened[key];
    final after = edited[key];
    if (deep.contains(key) && before is Map && after is Map && now[key] is Map) {
      out[key] = mergeEdit(opened: before.cast(), edited: after.cast(), now: (now[key] as Map).cast());
    } else if (jsonEncode(before) != jsonEncode(after)) {
      if (edited.containsKey(key)) {
        out[key] = after;
      } else {
        out.remove(key);
      }
    }
  }
  return out;
}
