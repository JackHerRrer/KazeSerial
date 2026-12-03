'use client';

import React, { useCallback, useEffect, useRef, useState } from 'react';
import Box from '@mui/material/Box';
import Button from '@mui/material/Button';
import TextField from '@mui/material/TextField';
import IconButton from '@mui/material/IconButton';
import Checkbox from '@mui/material/Checkbox';
import Table from '@mui/material/Table';
import TableBody from '@mui/material/TableBody';
import TableCell from '@mui/material/TableCell';
import TableHead from '@mui/material/TableHead';
import TableRow from '@mui/material/TableRow';
import Tooltip from '@mui/material/Tooltip';
import DeleteIcon from '@mui/icons-material/Delete';
import AddIcon from '@mui/icons-material/Add';
import EditIcon from '@mui/icons-material/Edit';
import ExpandMoreIcon from '@mui/icons-material/ExpandMore';
import ChevronRightIcon from '@mui/icons-material/ChevronRight';
import DragIndicatorIcon from '@mui/icons-material/DragIndicator';
import SubdirectoryArrowRightIcon from '@mui/icons-material/SubdirectoryArrowRight';
import SaveIcon from '@mui/icons-material/Save';
import ColorPickerButton from './ColorPickerButton';
import FolderOpenIcon from '@mui/icons-material/FolderOpen';
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import { writeTextFile, readTextFile, BaseDirectory } from '@tauri-apps/plugin-fs';
import { save as saveDialog, open as openDialog } from '@tauri-apps/plugin-dialog';



type HighlightSelectMode = 'match' | 'whole_line' | 'custom';

interface AdvancedSelection {
    id: number;
    color: string;
    selector: string;
}

interface HighligtConfig {
  id: number;
  text: string;
  color: string;
  is_regex: boolean;
  case_sensitive: boolean;
    whole_line: boolean;
    advanced: boolean;
    advanced_selections: AdvancedSelection[];
  focus: boolean;
  remove: boolean;
}

interface PersistedAdvancedSelection {
    id?: number;
    color?: string;
    selector?: string;
    custom_select?: string;
}

interface PersistedHighlightConfig {
    id?: number;
    text?: string;
    color?: string;
    is_regex?: boolean;
    case_sensitive?: boolean;
    whole_line?: boolean;
    advanced?: boolean;
    advanced_selections?: PersistedAdvancedSelection[];
    focus?: boolean;
    remove?: boolean;
    select_mode?: HighlightSelectMode;
    custom_select?: string;
}

interface HighlightMessagePayload {
    text: string;
    color: string;
    is_regex: boolean;
    case_sensitive: boolean;
    select_mode: HighlightSelectMode;
    focus: boolean;
    remove: boolean;
    advanced_selections?: Array<{
        color: string;
        custom_select: string;
    }>;
}

const DEFAULT_HIGHLIGHT_COLOR = '#cc7f12';
const COLOR_COLUMN_WIDTH = 30;
const CASE_SENSITIVE_COLUMN_WIDTH = 30;
const REGEX_COLUMN_WIDTH = 30;
const FOCUS_COLUMN_WIDTH = 30;
const REMOVE_COLUMN_WIDTH = 30;
const WHOLE_LINE_COLUMN_WIDTH = 30;
const ADVANCED_COLUMN_WIDTH = 30;
const DRAG_COLUMN_WIDTH = 28;
// Empty column at the left of the rules, which the group headers span: with the smaller left padding of the panel, the
// group headers stand out on the left while the rules stay where they were without groups
const RULE_INDENT_WIDTH = 8;
const SENTENCE_MIN_COLUMN_WIDTH = 180;
const OPTION_COLUMNS = [
        { label: 'Color', width: COLOR_COLUMN_WIDTH },
        { label: 'Case sens.', width: CASE_SENSITIVE_COLUMN_WIDTH },
        { label: 'Regexp', width: REGEX_COLUMN_WIDTH },
    { label: 'Focus', width: FOCUS_COLUMN_WIDTH },
    { label: 'Remove', width: REMOVE_COLUMN_WIDTH },
        { label: 'Whole line', width: WHOLE_LINE_COLUMN_WIDTH },
        { label: 'Advanced', width: ADVANCED_COLUMN_WIDTH },
] as const;
const OPTION_LABEL_RIGHT_OFFSET_PX = 10;
// Text fields of the rules (search and capture groups): tighter padding than the small size so the rules take less height
// and the text starts close to the left edge, a bit less at the bottom so the text, mostly without descenders, looks centered
const RULE_INPUT_SX = { '& .MuiInputBase-input': { pt: 0.5, pb: '1px', pl: 0.7, pr: 1 } };
const ACTION_COLUMN_WIDTH = 36;
const TABLE_MIN_WIDTH =
    RULE_INDENT_WIDTH +
    DRAG_COLUMN_WIDTH +
    SENTENCE_MIN_COLUMN_WIDTH +
    COLOR_COLUMN_WIDTH +
    CASE_SENSITIVE_COLUMN_WIDTH +
    REGEX_COLUMN_WIDTH +
    FOCUS_COLUMN_WIDTH +
    REMOVE_COLUMN_WIDTH +
    WHOLE_LINE_COLUMN_WIDTH +
    ADVANCED_COLUMN_WIDTH +
    ACTION_COLUMN_WIDTH;

/** Empty first cell of the rows of a group (rules, advanced rows, Add rule row), without bottom border so the rules look attached to their group */
const RULE_INDENT_CELL = (
    <TableCell sx={{ width: RULE_INDENT_WIDTH, minWidth: RULE_INDENT_WIDTH, maxWidth: RULE_INDENT_WIDTH, p: 0, borderBottom: 'none' }} />
);

const createAdvancedSelection = (
    color: string = DEFAULT_HIGHLIGHT_COLOR,
    selector: string = '',
): AdvancedSelection => ({
    id: newId(),
    color,
    selector,
});

const isInvalidRegex = (text: string, isRegex: boolean): boolean => {
    if (!isRegex || text.length === 0) return false;
    try { new RegExp(text); return false; } catch { return true; }
};

const countCaptureGroups = (pattern: string): number => {
    try {
        // Use a dummy match to count; RegExp doesn't expose group count directly
        // so we inspect the exec result length on an empty string
        const m = new RegExp(`(${pattern})|`).exec('');
        return m ? m.length - 2 : 0;
    } catch { return 0; }
};

const hasInvalidGroup = (selector: string, pattern: string): boolean => {
    if (!selector.trim()) return false;
    const total = countCaptureGroups(pattern);
    return selector.split(',').some(part => {
        const n = parseInt(part.trim(), 10);
        return !isNaN(n) && (n < 1 || n > total);
    });
};

const createDefaultHighlight = (): HighligtConfig => ({
    id: newId(),
    text: '',
    color: DEFAULT_HIGHLIGHT_COLOR,
    is_regex: false,
    case_sensitive: true,
    whole_line: false,
    advanced: false,
    advanced_selections: [],
    focus: true,
    remove: false,
});

const DEFAULT_GROUP_NAME = 'Default';
// Rules of a disabled group stay editable but look inactive
const DISABLED_GROUP_OPACITY = 0.45;
const NEW_GROUP_NAME = 'New group';

/** Group of rules of the table: only to make a long list of rules easier to read */
interface HighlightGroup {
    id: number;
    name: string;
    // The rules of a disabled group are kept but not applied
    enabled: boolean;
    rules: HighligtConfig[];
}

interface PersistedHighlightGroup {
    id?: number;
    name?: string;
    enabled?: boolean;
    rules?: PersistedHighlightConfig[];
}

/** Content of highlight_settings.json and of the files written by Save */
interface PersistedHighlightFile {
    groups?: PersistedHighlightGroup[];
}

const newId = (): number => Date.now() + Math.floor(Math.random() * 1000000);

const createGroup = (name: string, rules: HighligtConfig[] = []): HighlightGroup => ({ id: newId(), name, enabled: true, rules });

const toHighlightPayload = (highlights: HighligtConfig[]): HighlightMessagePayload[] =>
    highlights.map((highlight) => {
        // Without any group selected, the backend colors the whole matches
        const isAdvanced = highlight.advanced && highlight.is_regex;
        return {
            text: highlight.text,
            color: highlight.color,
            is_regex: highlight.is_regex,
            case_sensitive: highlight.case_sensitive,
            select_mode: isAdvanced ? 'custom' : highlight.whole_line ? 'whole_line' : 'match',
            focus: highlight.focus,
            remove: highlight.remove,
            advanced_selections: isAdvanced
                ? highlight.advanced_selections.map((selection) => ({ color: selection.color, custom_select: selection.selector }))
                : undefined,
        };
    });

/** Rules of the enabled groups, in priority order: group after group, as the backend applies them */
const flattenEnabledRules = (groups: HighlightGroup[]): HighligtConfig[] =>
    groups.flatMap((group) => group.enabled ? group.rules : []);

/** Groups as stored in highlight_settings.json and in the files written by Save */
const toPersistedFile = (groups: HighlightGroup[]) => ({ groups });

// Delay without any rule change before the logs are refreshed, so typing a pattern does not
// reprocess the whole log on every key
const AUTO_REFRESH_DELAY_MS = 300;

type SetGroups = (newValue: HighlightGroup[], options?: { refresh?: boolean; persist?: boolean }) => void;

export function useCustomHilightsState(): [HighlightGroup[] | undefined, SetGroups] {
    const [value, setValue] = useState<HighlightGroup[]>();
    const refreshTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);

    useEffect(() => () => clearTimeout(refreshTimer.current), []);

    // The main and focus logs are refreshed with the new rules, unless `refresh` is false.
    // The groups are saved to highlight_settings.json, unless `persist` is false
    const customSetValue = useCallback<SetGroups>((newValue, { refresh = true, persist = true } = {}) => {
        setValue(newValue);
        invoke<void>('set_highlights', {
            highlights: toHighlightPayload(flattenEnabledRules(newValue)),
            // Read by the MCP get_highlights tool; the backend ignores the ids
            groups: newValue.map((group) => ({ name: group.name, enabled: group.enabled, rules: group.rules })),
        })
            .then(() => {
                if (refresh) {
                    clearTimeout(refreshTimer.current);
                    refreshTimer.current = setTimeout(() => {
                        invoke<void>('refresh_logs').catch((err: unknown) => console.error(err));
                    }, AUTO_REFRESH_DELAY_MS);
                }
                if (persist) return saveHighlightsToFile(newValue);
            })
            .catch((err: unknown) => console.error(err));
    }, []);

    return [value, customSetValue];
}

/** Persists highlight groups to AppConfig/highlight_settings.json */
async function saveHighlightsToFile(groups: HighlightGroup[]) {
    try {
        await writeTextFile('highlight_settings.json', JSON.stringify(toPersistedFile(groups), null, 2), {
            baseDir: BaseDirectory.AppConfig,
        });
    } catch (e) {
        console.error('Failed to save highlights:', e);
    }
}

const isHighlightSelectMode = (value: unknown): value is HighlightSelectMode =>
    value === 'match' || value === 'whole_line' || value === 'custom';

const getSelectModeFromPersisted = (highlight: PersistedHighlightConfig): HighlightSelectMode => {
    if (isHighlightSelectMode(highlight.select_mode)) return highlight.select_mode;
    if (highlight.whole_line) return 'whole_line';
    return 'match';
};

const normalizeSelectMode = (isRegex: boolean, selectMode: HighlightSelectMode): HighlightSelectMode =>
    (!isRegex && selectMode === 'custom') ? 'match' : selectMode;

/** Parses a persisted JSON config entry into a runtime HighligtConfig, with safe defaults */
function parsePersistedHighlight(h: PersistedHighlightConfig): HighligtConfig {
    const isRegex = h.is_regex ?? true;
    const color = h.color ?? DEFAULT_HIGHLIGHT_COLOR;
    const selectMode = normalizeSelectMode(isRegex, getSelectModeFromPersisted(h));
    const explicitAdvanced = typeof h.advanced === 'boolean' ? h.advanced : selectMode === 'custom';
    const advancedEnabled = explicitAdvanced && isRegex;
    const persistedAdvancedSelections = (h.advanced_selections ?? []).map((s) => ({
        id: s.id ?? newId(),
        color: s.color ?? color,
        selector: s.selector ?? s.custom_select ?? '',
    }));
    return {
        id: h.id ?? newId(),
        text: h.text ?? '',
        color,
        is_regex: isRegex,
        case_sensitive: h.case_sensitive ?? true,
        whole_line: advancedEnabled ? false : (h.whole_line ?? selectMode === 'whole_line'),
        advanced: advancedEnabled,
        advanced_selections: advancedEnabled
            ? (persistedAdvancedSelections.length > 0
                ? persistedAdvancedSelections
                : [createAdvancedSelection(color, h.custom_select ?? '')])
            : [],
        focus: h.remove ? false : (h.focus ?? true),
        remove: h.remove ?? false,
    };
}

/**
 * Parses the content of highlight_settings.json or of a file opened with Load. A file of the
 * former format, a plain array of rules, becomes a single Default group.
 */
/** Groups collapsed at launch and after a Load: all but the last one, where new rules usually go */
const allButLastGroupIds = (groups: HighlightGroup[]): ReadonlySet<number> =>
    new Set(groups.slice(0, -1).map((g) => g.id));

function parsePersistedGroups(data: unknown): HighlightGroup[] {
    if (Array.isArray(data)) {
        return [createGroup(DEFAULT_GROUP_NAME, (data as PersistedHighlightConfig[]).map(parsePersistedHighlight))];
    }
    const groups = (data as PersistedHighlightFile | null)?.groups;
    if (!Array.isArray(groups)) throw new Error('Not a highlight rules file');
    const parsed = groups.map((g) => ({
        id: g.id ?? newId(),
        name: typeof g.name === 'string' && g.name.trim() ? g.name : DEFAULT_GROUP_NAME,
        enabled: g.enabled ?? true,
        rules: (g.rules ?? []).map(parsePersistedHighlight),
    }));
    return parsed.length > 0 ? parsed : [createGroup(DEFAULT_GROUP_NAME)];
}

/** Request of the MCP add_highlight tool (`mcp-add-highlight` event) */
interface McpAddHighlightPayload {
    rule: PersistedHighlightConfig;
    group: string | null;
}

/**
 * Appends `rule` to the group named `groupName` (the first one with that name), to a new group
 * with that name when there is none, or to the last group without a name.
 */
function addRuleToGroup(groups: HighlightGroup[], rule: HighligtConfig, groupName: string | null): HighlightGroup[] {
    const index = groupName == null
        ? groups.length - 1
        : groups.findIndex((g) => g.name === groupName);
    if (index < 0) {
        return [...groups, createGroup(groupName ?? DEFAULT_GROUP_NAME, [rule])];
    }
    return groups.map((g, i) => i === index ? { ...g, rules: [...g.rules, rule] } : g);
}

/** Where a dragged rule goes in its target group */
type RuleDropPlace = 'start' | 'end' | { ruleId: number; position: DropPosition };

type DropPosition = 'before' | 'after';

type DragSource = { kind: 'rule' | 'group'; id: number };

/** Row the pointer is over during a drag */
type DropTarget =
    | { kind: 'rule' | 'child'; groupId: number; rule: HighligtConfig }
    | { kind: 'header' | 'add'; groupId: number };

/** Result of a drop: the row showing the insertion indicator, and the move to make */
interface DropResolution {
    indicator: { key: string; position: DropPosition };
    move:
        | { kind: 'rule'; groupId: number; place: RuleDropPlace }
        | { kind: 'group'; anchorGroupId: number; position: DropPosition };
}

/** Half of the hovered row the pointer is in */
const pointerHalf = (event: React.DragEvent<HTMLElement>): DropPosition => {
    const rowRect = event.currentTarget.getBoundingClientRect();
    return event.clientY < rowRect.top + rowRect.height / 2 ? 'before' : 'after';
};

/** Group name being edited: Enter or leaving the field keeps it, Escape keeps the previous one */
const GroupNameField: React.FC<{ initial: string; onDone: (name: string | null) => void }> = ({ initial, onDone }) => {
    const [draft, setDraft] = useState(initial);
    // Escape unmounts the field, which may blur it: the name must not be kept then
    const done = useRef(false);
    const finish = (name: string | null) => {
        if (done.current) return;
        done.current = true;
        onDone(name);
    };
    return (
        <TextField
            size="small"
            autoFocus
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            onFocus={(e) => e.target.select()}
            onBlur={() => finish(draft)}
            onKeyDown={(e) => {
                if (e.key === 'Enter') finish(draft);
                if (e.key === 'Escape') finish(null);
            }}
            onClick={(e) => e.stopPropagation()}
            sx={{ flex: 1, minWidth: 0, ...RULE_INPUT_SX, '& .MuiInputBase-input': { ...RULE_INPUT_SX['& .MuiInputBase-input'], fontWeight: 'bold' } }}
        />
    );
};

const HighLighSettings: React.FC = () => {
    const [groups, setGroups] = useCustomHilightsState();
    const [dragged, setDragged] = useState<DragSource | null>(null);
    const [dropIndicator, setDropIndicator] = useState<DropResolution['indicator'] | null>(null);
    // UI state only, not saved: every group but the last is collapsed at launch and after a Load
    const [collapsedGroupIds, setCollapsedGroupIds] = useState<ReadonlySet<number>>(new Set());
    const [renamingGroupId, setRenamingGroupId] = useState<number | null>(null);

    // Load highlights from AppConfig on mount
    useEffect(() => {
        readTextFile('highlight_settings.json', { baseDir: BaseDirectory.AppConfig })
            .then(result => {
                const loaded = parsePersistedGroups(JSON.parse(result));
                // No refresh for the saved rules: at launch there are no logs yet
                setGroups(loaded, { refresh: false });
                setCollapsedGroupIds(allButLastGroupIds(loaded));
            })
            .catch(e => {
                console.error('Failed to load highlights:', e);
                // Not saved, so a file that could not be read is only replaced on the next change
                setGroups([createGroup(DEFAULT_GROUP_NAME)], { refresh: false, persist: false });
            });
    }, [setGroups]);

    // Latest groups, read by the MCP listener without re-subscribing on every change
    const groupsRef = useRef(groups);
    useEffect(() => {
        groupsRef.current = groups;
    }, [groups]);

    // Rule added by an MCP client (add_highlight): appended as if the user had filled a new row
    useEffect(() => {
        const unlisten = listen<McpAddHighlightPayload>('mcp-add-highlight', (e) => {
            const rule = parsePersistedHighlight({ ...e.payload.rule, id: newId() });
            // Updated right away so rules added in quick succession are all kept
            const next = addRuleToGroup(groupsRef.current ?? [], rule, e.payload.group);
            groupsRef.current = next;
            // add_highlight refreshes the logs itself, before returning to the MCP client
            setGroups(next, { refresh: false });
        });
        return () => { unlisten.then(f => f()); };
    }, [setGroups]);

    /** Replaces the rule `id`, in whichever group it is, by `update(rule)` */
    const updateRule = (id: number, update: (rule: HighligtConfig) => HighligtConfig) => {
        if (groups == undefined) return;
        setGroups(groups.map(g => g.rules.some(r => r.id === id)
            ? { ...g, rules: g.rules.map(r => r.id === id ? update(r) : r) }
            : g));
    };

    const updateGroup = (groupId: number, update: (group: HighlightGroup) => HighlightGroup) => {
        if (groups == undefined) return;
        setGroups(groups.map(g => g.id === groupId ? update(g) : g));
    };

    const handleAddHighlight = (groupId: number) => {
        updateGroup(groupId, g => ({ ...g, rules: [...g.rules, createDefaultHighlight()] }));
    };

    const handleRemoveHighlight = (id: number) => {
        if (groups == undefined) return;
        setGroups(groups.map(g => ({ ...g, rules: g.rules.filter(r => r.id !== id) })));
    };

    const handleAddGroup = () => {
        const group = createGroup(NEW_GROUP_NAME);
        setGroups([...(groups ?? []), group], { refresh: false });
        setRenamingGroupId(group.id);
    };

    // Rules of the group are deleted with it. The last group cannot be deleted
    const handleRemoveGroup = (groupId: number) => {
        if (groups == undefined || groups.length <= 1) return;
        const group = groups.find(g => g.id === groupId);
        // Without rules, the logs do not change
        setGroups(groups.filter(g => g.id !== groupId), { refresh: (group?.rules.length ?? 0) > 0 });
    };

    const handleRenameDone = (groupId: number, name: string | null) => {
        setRenamingGroupId(null);
        if (name == null || !name.trim()) return;
        updateGroup(groupId, g => ({ ...g, name }));
    };

    const toggleGroupCollapsed = (groupId: number) => {
        setCollapsedGroupIds(prev => {
            const next = new Set(prev);
            if (!next.delete(groupId)) next.add(groupId);
            return next;
        });
    };

    const handleHighlightChange = (id: number, field: 'text' | 'color', value: string) => {
        updateRule(id, f => ({ ...f, [field]: value }));
    };

    const handleHighlightIsRegexChange = (id: number, value: boolean) => {
        updateRule(id, f => value
            ? { ...f, is_regex: true }
            : { ...f, is_regex: false, advanced: false, advanced_selections: [] });
    };

    const handleHighlightWholeLineChange = (id: number, value: boolean) => {
        updateRule(id, f => ({ ...f, whole_line: f.advanced ? false : value }));
    };

    const handleHighlightAdvancedChange = (id: number, value: boolean) => {
        updateRule(id, f => {
            if (!value || !f.is_regex) {
                return { ...f, advanced: false, advanced_selections: [] };
            }
            return {
                ...f,
                advanced: true,
                whole_line: false,
                advanced_selections: f.advanced_selections.length > 0
                    ? f.advanced_selections
                    : [createAdvancedSelection(f.color, '')],
            };
        });
    };

    const handleAddAdvancedSelection = (id: number) => {
        updateRule(id, f => ({
            ...f,
            advanced_selections: [...f.advanced_selections, createAdvancedSelection(f.color, '')],
        }));
    };

    const handleRemoveAdvancedSelection = (id: number, selectionId: number) => {
        updateRule(id, f => f.advanced_selections.length <= 1
            ? f
            : { ...f, advanced_selections: f.advanced_selections.filter(s => s.id !== selectionId) });
    };

    const handleAdvancedSelectionChange = (
        id: number,
        selectionId: number,
        field: 'color' | 'selector',
        value: string,
    ) => {
        updateRule(id, f => ({
            ...f,
            advanced_selections: f.advanced_selections.map((selection) =>
                selection.id === selectionId ? { ...selection, [field]: value } : selection,
            ),
        }));
    };

    const handleHighlightFocusChange = (id: number, value: boolean) => {
        updateRule(id, f => ({ ...f, focus: value }));
    };

    const handleHighlightRemoveChange = (id: number, value: boolean) => {
        updateRule(id, f => ({ ...f, remove: value, focus: value ? false : f.focus }));
    };

    /** Moves the rule `ruleId` to `place` in the group `groupId`, possibly another group */
    const moveRule = (ruleId: number, groupId: number, place: RuleDropPlace) => {
        if (groups == undefined) return;
        if (typeof place === 'object' && place.ruleId === ruleId) return;
        let moved: HighligtConfig | undefined;
        const without = groups.map(g => {
            const rule = g.rules.find(r => r.id === ruleId);
            if (!rule) return g;
            moved = rule;
            return { ...g, rules: g.rules.filter(r => r.id !== ruleId) };
        });
        if (!moved) return;
        const rule = moved;
        setGroups(without.map(g => {
            if (g.id !== groupId) return g;
            let index = g.rules.length;
            if (place === 'start') {
                index = 0;
            } else if (typeof place === 'object') {
                const anchor = g.rules.findIndex(r => r.id === place.ruleId);
                if (anchor >= 0) index = place.position === 'before' ? anchor : anchor + 1;
            }
            const rules = [...g.rules];
            rules.splice(index, 0, rule);
            return { ...g, rules };
        }));
    };

    /** Moves the group `groupId` with its rules before or after the group `anchorGroupId` */
    const moveGroup = (groupId: number, anchorGroupId: number, position: DropPosition) => {
        if (groups == undefined || groupId === anchorGroupId) return;
        const group = groups.find(g => g.id === groupId);
        if (!group) return;
        const without = groups.filter(g => g.id !== groupId);
        const anchor = without.findIndex(g => g.id === anchorGroupId);
        if (anchor < 0) return;
        without.splice(position === 'before' ? anchor : anchor + 1, 0, group);
        setGroups(without);
    };

    /** Last row shown of a group: its header when collapsed, its Add rule row otherwise */
    const lastRowKey = (groupId: number) => collapsedGroupIds.has(groupId) ? `header:${groupId}` : `add:${groupId}`;

    /** What dropping the dragged rule or group on `target` would do, or null when it cannot be dropped there */
    const resolveDrop = (target: DropTarget, event: React.DragEvent<HTMLElement>): DropResolution | null => {
        if (dragged == null) return null;
        if (dragged.kind === 'rule') {
            switch (target.kind) {
                case 'rule':
                case 'child': {
                    if (target.rule.id === dragged.id) return null;
                    // The advanced child row belongs to the rule above it: dropping on it goes after the rule
                    const position = target.kind === 'child' ? 'after' : pointerHalf(event);
                    const hasChild = target.rule.advanced;
                    const key = position === 'after' && hasChild ? `child:${target.rule.id}` : `rule:${target.rule.id}`;
                    return {
                        indicator: { key, position },
                        move: { kind: 'rule', groupId: target.groupId, place: { ruleId: target.rule.id, position } },
                    };
                }
                case 'header':
                    return {
                        indicator: { key: `header:${target.groupId}`, position: 'after' },
                        move: { kind: 'rule', groupId: target.groupId, place: 'start' },
                    };
                case 'add':
                    return {
                        indicator: { key: `add:${target.groupId}`, position: 'before' },
                        move: { kind: 'rule', groupId: target.groupId, place: 'end' },
                    };
            }
        }
        if (target.groupId === dragged.id) return null;
        const position = target.kind === 'header' ? pointerHalf(event) : 'after';
        return {
            indicator: position === 'before'
                ? { key: `header:${target.groupId}`, position }
                : { key: lastRowKey(target.groupId), position },
            move: { kind: 'group', anchorGroupId: target.groupId, position },
        };
    };

    const handleDragStart = (source: DragSource) => (event: React.DragEvent<HTMLButtonElement>) => {
        event.dataTransfer.effectAllowed = 'move';
        event.dataTransfer.setData('text/plain', String(source.id));
        setDragged(source);
        setDropIndicator(null);
    };

    const handleDragEnd = () => {
        setDragged(null);
        setDropIndicator(null);
    };

    /** Drag-and-drop handlers of a row */
    const dropHandlers = (target: DropTarget) => ({
        onDragOver: (event: React.DragEvent<HTMLTableRowElement>) => {
            const drop = resolveDrop(target, event);
            if (drop == null) {
                setDropIndicator(null);
                return;
            }
            event.preventDefault();
            event.dataTransfer.dropEffect = 'move';
            setDropIndicator(prev =>
                prev?.key === drop.indicator.key && prev.position === drop.indicator.position ? prev : drop.indicator);
        },
        onDrop: (event: React.DragEvent<HTMLTableRowElement>) => {
            event.preventDefault();
            const drop = resolveDrop(target, event);
            if (drop != null && dragged != null) {
                if (drop.move.kind === 'rule') moveRule(dragged.id, drop.move.groupId, drop.move.place);
                else moveGroup(dragged.id, drop.move.anchorGroupId, drop.move.position);
            }
            setDragged(null);
            setDropIndicator(null);
        },
    });

    /** 2px insertion indicator above or below the row `key`, when it is the drop target */
    const indicatorSx = (key: string) => {
        if (dropIndicator?.key !== key) return {};
        const side = dropIndicator.position === 'before' ? 'borderTop' : 'borderBottom';
        // Not under the indent and drag handle cells, which are a single cell in a group header
        const firstCell = key.startsWith('header:') ? 2 : 3;
        return { [`& td:nth-of-type(n+${firstCell})`]: { [side]: '2px solid', [`${side}Color`]: 'primary.main' } };
    };

    /** Whether the row of the rule `ruleId` in the group `groupId` is being dragged, alone or with its group */
    const isDragged = (groupId: number, ruleId?: number) =>
        dragged != null && (dragged.kind === 'group' ? dragged.id === groupId : dragged.id === ruleId);

    const renderRule = (group: HighlightGroup, filter: HighligtConfig) => (
            <React.Fragment key={filter.id}>
                <TableRow
                    {...dropHandlers({ kind: 'rule', groupId: group.id, rule: filter })}
                    sx={{
                        opacity: isDragged(group.id, filter.id) ? 0.6 : group.enabled ? 1 : DISABLED_GROUP_OPACITY,
                        ...(filter.advanced && filter.advanced_selections.length > 0 && { '& td, & th': { borderBottom: 'none' } }),
                        ...indicatorSx(`rule:${filter.id}`),
                    }}
                >
                    {RULE_INDENT_CELL}
                    <TableCell
                        align="center"
                        sx={{
                            width: DRAG_COLUMN_WIDTH,
                            minWidth: DRAG_COLUMN_WIDTH,
                            maxWidth: DRAG_COLUMN_WIDTH,
                            p: 0,
                            borderBottom: 'none',
                        }}
                    >
                        <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center' }}>
                            <IconButton
                                size="small"
                                draggable
                                onDragStart={handleDragStart({ kind: 'rule', id: filter.id })}
                                onDragEnd={handleDragEnd}
                                sx={{ p: 0.25, cursor: 'grab', '&:active': { cursor: 'grabbing' } }}
                                aria-label="Reorder filter"
                                title="Drag to reorder"
                            >
                                <DragIndicatorIcon fontSize="small" />
                            </IconButton>
                        </Box>
                    </TableCell>
                    {/* No left padding so the field touches the drag handle, a bit on the right to keep some space before the color. Little
                        bottom padding when the advanced row follows, to keep the two rows close */}
                    <TableCell sx={{ minWidth: SENTENCE_MIN_COLUMN_WIDTH, pl: 0, pr: 1, ...(filter.advanced && { pb: '2px' }) }}>
                        <TextField
                            size="small"
                            placeholder="Filter text"
                            value={filter.text}
                            onChange={(e) => handleHighlightChange(filter.id, 'text', e.target.value)}
                            fullWidth
                            error={isInvalidRegex(filter.text, filter.is_regex)}
                            sx={RULE_INPUT_SX}
                        />
                    </TableCell>
                    <TableCell
                        align="center"
                        sx={{ width: COLOR_COLUMN_WIDTH, minWidth: COLOR_COLUMN_WIDTH, maxWidth: COLOR_COLUMN_WIDTH, p: 0 }}
                    >
                        <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center' }}>
                            <ColorPickerButton
                                value={filter.color.slice(0, 7)}
                                onChange={(color) => handleHighlightChange(filter.id, 'color', color)}
                                disabled={filter.remove || filter.advanced}
                                opacity={filter.advanced ? 0.2 : filter.remove ? 0.45 : 1}
                            />
                        </Box>
                    </TableCell>
                    <TableCell
                        align="center"
                        sx={{ width: CASE_SENSITIVE_COLUMN_WIDTH, minWidth: CASE_SENSITIVE_COLUMN_WIDTH, maxWidth: CASE_SENSITIVE_COLUMN_WIDTH, p: 0 }}
                    >
                        <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center' }}>
                            <Tooltip title="Case sensitive: Match text with case sensitivity" placement="top" arrow>
                                <Checkbox
                                    size="small"
                                    checked={filter.case_sensitive}
                                    onChange={(e) => updateRule(filter.id, f => ({ ...f, case_sensitive: e.target.checked }))}
                                />
                            </Tooltip>
                        </Box>
                    </TableCell>
                    <TableCell
                        align="center"
                        sx={{ width: REGEX_COLUMN_WIDTH, minWidth: REGEX_COLUMN_WIDTH, maxWidth: REGEX_COLUMN_WIDTH, p: 0 }}
                    >
                        <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center' }}>
                            <Tooltip title="Regexp: Treat the search as a regular expression" placement="top" arrow>
                                <Checkbox
                                    size="small"
                                    checked={filter.is_regex}
                                    onChange={(e) => handleHighlightIsRegexChange(filter.id, e.target.checked)}
                                />
                            </Tooltip>
                        </Box>
                    </TableCell>
                    <TableCell
                        align="center"
                        sx={{ width: FOCUS_COLUMN_WIDTH, minWidth: FOCUS_COLUMN_WIDTH, maxWidth: FOCUS_COLUMN_WIDTH, p: 0 }}
                    >
                        <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center' }}>
                            <Tooltip title="Focus: Display the whole line in the focus panel" placement="top" arrow>
                                <span>
                                    <Checkbox
                                        size="small"
                                        checked={filter.focus}
                                        disabled={filter.remove}
                                        onChange={(e) => handleHighlightFocusChange(filter.id, e.target.checked)}
                                    />
                                </span>
                            </Tooltip>
                        </Box>
                    </TableCell>
                    <TableCell
                        align="center"
                        sx={{ width: REMOVE_COLUMN_WIDTH, minWidth: REMOVE_COLUMN_WIDTH, maxWidth: REMOVE_COLUMN_WIDTH, p: 0 }}
                    >
                        <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center' }}>
                            <Tooltip title="Remove: Remove the text instead of highlighting it" placement="top" arrow>
                                <Checkbox
                                    size="small"
                                    checked={filter.remove}
                                    onChange={(e) => handleHighlightRemoveChange(filter.id, e.target.checked)}
                                />
                            </Tooltip>
                        </Box>
                    </TableCell>
                    <TableCell
                        align="center"
                        sx={{ width: WHOLE_LINE_COLUMN_WIDTH, minWidth: WHOLE_LINE_COLUMN_WIDTH, maxWidth: WHOLE_LINE_COLUMN_WIDTH, p: 0 }}
                    >
                        <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center' }}>
                            <Tooltip title="Whole line: Highlight or remove the entire line instead of just the matched text" placement="top" arrow>
                                <span>
                                    <Checkbox
                                        size="small"
                                        checked={filter.whole_line}
                                        disabled={filter.advanced}
                                        onChange={(e) => handleHighlightWholeLineChange(filter.id, e.target.checked)}
                                    />
                                </span>
                            </Tooltip>
                        </Box>
                    </TableCell>
                    <TableCell
                        align="center"
                        sx={{ width: ADVANCED_COLUMN_WIDTH, minWidth: ADVANCED_COLUMN_WIDTH, maxWidth: ADVANCED_COLUMN_WIDTH, p: 0 }}
                    >
                        <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center' }}>
                            <Tooltip title="Advanced: Enable advanced mode to colorize individual regex capture groups with different colors (requires regex)" placement="top" arrow>
                                <span>
                                    <Checkbox
                                        size="small"
                                        checked={filter.advanced}
                                        disabled={!filter.is_regex}
                                        onChange={(e) => handleHighlightAdvancedChange(filter.id, e.target.checked)}
                                    />
                                </span>
                            </Tooltip>
                        </Box>
                    </TableCell>
                    <TableCell
                        align="center"
                        sx={{ width: ACTION_COLUMN_WIDTH, minWidth: ACTION_COLUMN_WIDTH, maxWidth: ACTION_COLUMN_WIDTH, p: 0 }}
                    >
                        <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center' }}>
                            <Tooltip title="Delete this rule" placement="top" arrow>
                                <IconButton size="small" sx={{ p: 0.5 }} onClick={() => handleRemoveHighlight(filter.id)}>
                                    <DeleteIcon />
                                </IconButton>
                            </Tooltip>
                        </Box>
                    </TableCell>
                </TableRow>

                {filter.advanced && (
                    <TableRow
                        {...dropHandlers({ kind: 'child', groupId: group.id, rule: filter })}
                        sx={{ opacity: isDragged(group.id, filter.id) ? 0.6 : group.enabled ? 1 : DISABLED_GROUP_OPACITY, ...indicatorSx(`child:${filter.id}`) }}
                    >
                        {RULE_INDENT_CELL}
                        <TableCell
                            sx={{
                                width: DRAG_COLUMN_WIDTH,
                                minWidth: DRAG_COLUMN_WIDTH,
                                maxWidth: DRAG_COLUMN_WIDTH,
                                p: 0,
                                borderBottom: 'none',
                            }}
                        />
                        <TableCell
                            colSpan={8}
                            sx={{ p: 0.5, pt: 0, pl: 4 }}
                        >
                            <Box sx={{ display: 'flex', alignItems: 'center', gap: 0.5, flexWrap: 'wrap' }}>
                                <SubdirectoryArrowRightIcon sx={{ color: 'text.disabled', fontSize: '1.1rem', mr: 0.5 }} />
                                {filter.advanced_selections.map((selection) => (
                                    <Box
                                        key={selection.id}
                                        sx={{ display: 'flex', alignItems: 'center', gap: 0.25 }}
                                    >
                                        <ColorPickerButton
                                            value={selection.color.slice(0, 7)}
                                            onChange={(color) => handleAdvancedSelectionChange(filter.id, selection.id, 'color', color)}
                                            disabled={filter.remove}
                                            opacity={filter.remove ? 0.45 : 1}
                                        />
                                        <Tooltip
                                            title="Enter the numbers of the capture groups from your regular expression that you want to colorize, separated by commas (e.g. 1,2). In a regex, parentheses define groups numbered left to right starting at 1. For example, with the regex '(\w+): (\d+)', group 1 matches the word before the colon and group 2 matches the number after it."
                                            placement="top"
                                            arrow
                                        >
                                            <span>
                                                <TextField
                                                    size="small"
                                                    placeholder="1,2"
                                                    value={selection.selector}
                                                    onChange={(e) =>
                                                        handleAdvancedSelectionChange(filter.id, selection.id, 'selector', e.target.value)
                                                    }
                                                    disabled={filter.remove}
                                                    error={hasInvalidGroup(selection.selector, filter.text)}
                                                    sx={{ width: 55, ...RULE_INPUT_SX }}
                                                />
                                            </span>
                                        </Tooltip>
                                        {filter.advanced_selections.length > 1 && (
                                            <IconButton
                                                size="small"
                                                sx={{ p: 0.25 }}
                                                onClick={() => handleRemoveAdvancedSelection(filter.id, selection.id)}
                                            >
                                                <DeleteIcon fontSize="small" />
                                            </IconButton>
                                        )}
                                    </Box>
                                ))}
                                <IconButton
                                    size="small"
                                    sx={{ p: 0.5 }}
                                    onClick={() => handleAddAdvancedSelection(filter.id)}
                                >
                                    <AddIcon fontSize="small" />
                                </IconButton>
                            </Box>
                        </TableCell>
                    </TableRow>
                )}
            </React.Fragment>
    );

    const renderGroup = (group: HighlightGroup) => {
        const collapsed = collapsedGroupIds.has(group.id);
        return (
            <React.Fragment key={group.id}>
                <TableRow
                    {...dropHandlers({ kind: 'header', groupId: group.id })}
                    sx={{
                        bgcolor: 'rgba(255,255,255,0.04)',
                        opacity: isDragged(group.id) ? 0.6 : 1,
                        ...indicatorSx(`header:${group.id}`),
                    }}
                >
                    {/* Spans the indent column of the rules, with the handle on its left, so the header stands out from its rules */}
                    <TableCell colSpan={2} sx={{ p: 0 }}>
                        <Box sx={{ display: 'flex', justifyContent: 'flex-start', alignItems: 'center' }}>
                            <IconButton
                                size="small"
                                draggable
                                onDragStart={handleDragStart({ kind: 'group', id: group.id })}
                                onDragEnd={handleDragEnd}
                                sx={{ p: 0.25, cursor: 'grab', '&:active': { cursor: 'grabbing' } }}
                                aria-label="Reorder group"
                                title="Drag to reorder"
                            >
                                <DragIndicatorIcon fontSize="small" />
                            </IconButton>
                        </Box>
                    </TableCell>
                    <TableCell colSpan={8} sx={{ pl: 0, pr: 0.5, py: 0.25 }}>
                        <Box sx={{ display: 'flex', alignItems: 'center', gap: 0.5, minHeight: 30 }}>
                            {/* Pulled left over the empty end of the handle cell, next to the handle */}
                            <IconButton
                                size="small"
                                sx={{ p: 0.25, ml: `-${RULE_INDENT_WIDTH}px` }}
                                onClick={() => toggleGroupCollapsed(group.id)}
                                aria-label={collapsed ? 'Expand group' : 'Collapse group'}
                            >
                                {collapsed ? <ChevronRightIcon fontSize="small" /> : <ExpandMoreIcon fontSize="small" />}
                            </IconButton>
                            <Tooltip title={group.enabled ? 'Disable the rules of this group' : 'Enable the rules of this group'} placement="top" arrow>
                                <Checkbox
                                    size="small"
                                    checked={group.enabled}
                                    onChange={(e) => updateGroup(group.id, g => ({ ...g, enabled: e.target.checked }))}
                                    sx={{ p: 0.25 }}
                                />
                            </Tooltip>
                            {renamingGroupId === group.id ? (
                                <GroupNameField initial={group.name} onDone={(name) => handleRenameDone(group.id, name)} />
                            ) : (
                                // A double click renames, like the pencil. Its first click has collapsed or expanded the
                                // group and its second one is ignored (detail 2), so the double click toggles it back
                                <Box
                                    onClick={(e) => { if (e.detail <= 1) toggleGroupCollapsed(group.id); }}
                                    onDoubleClick={() => {
                                        toggleGroupCollapsed(group.id);
                                        setRenamingGroupId(group.id);
                                    }}
                                    sx={{ flex: 1, minWidth: 0, cursor: 'pointer', userSelect: 'none', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}
                                >
                                    <Box component="span" sx={{ fontWeight: 'bold', color: group.enabled ? undefined : 'text.disabled' }}>{group.name}</Box>
                                    <Box component="span" sx={{ color: 'text.secondary', ml: 0.75 }}>({group.rules.length})</Box>
                                </Box>
                            )}
                            <Tooltip title="Rename this group" placement="top" arrow>
                                <IconButton size="small" sx={{ p: 0.5 }} onClick={() => setRenamingGroupId(group.id)}>
                                    <EditIcon fontSize="small" />
                                </IconButton>
                            </Tooltip>
                        </Box>
                    </TableCell>
                    <TableCell
                        align="center"
                        sx={{ width: ACTION_COLUMN_WIDTH, minWidth: ACTION_COLUMN_WIDTH, maxWidth: ACTION_COLUMN_WIDTH, p: 0 }}
                    >
                        <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center' }}>
                            <Tooltip title="Delete this group and its rules" placement="top" arrow>
                                <span>
                                    <IconButton
                                        size="small"
                                        sx={{ p: 0.5 }}
                                        disabled={(groups?.length ?? 0) <= 1}
                                        onClick={() => handleRemoveGroup(group.id)}
                                    >
                                        <DeleteIcon />
                                    </IconButton>
                                </span>
                            </Tooltip>
                        </Box>
                    </TableCell>
                </TableRow>
                {!collapsed && group.rules.map((filter) => renderRule(group, filter))}
                {!collapsed && (
                    <TableRow
                        {...dropHandlers({ kind: 'add', groupId: group.id })}
                        sx={{ opacity: isDragged(group.id) ? 0.6 : 1, ...indicatorSx(`add:${group.id}`) }}
                    >
                        {RULE_INDENT_CELL}
                        <TableCell sx={{ p: 0, borderBottom: 'none' }} />
                        <TableCell colSpan={9} align="center" sx={{ p: 0 }}>
                            <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center', minHeight: 34 }}>
                                {/* Same style as the Add group button */}
                                <Button size="small" startIcon={<AddIcon />} onClick={() => handleAddHighlight(group.id)} sx={{ textTransform: 'none' }}>
                                    Add rule
                                </Button>
                            </Box>
                        </TableCell>
                    </TableRow>
                )}
            </React.Fragment>
        );
    };

    return (
        // Fills the panel height so the table scrolls by itself, below its sticky header
        <Box sx={{ display: 'flex', flexDirection: 'column', gap: 1, mt: 0, width: '100%', height: '100%' }}>
            {/* Above the sticky table header, which they overlap. Left margin so they keep the 12px of the other panels,
                the panel having a smaller left padding for the group headers */}
            <Box sx={{ display: 'flex', gap: 1, justifyContent: 'flex-start', position: 'relative', zIndex: 3, mb: '-42px', ml: 1 }}>
                <IconButton
                    size="medium"
                    title="Load highlight rules from file"
                    onClick={async () => {
                        const filePath = await openDialog({ directory: false, multiple: false, filters: [{ name: 'Highlights', extensions: ['json'] }] }).catch(() => undefined);
                        if (!filePath) return;
                        try {
                            const result = await readTextFile(filePath);
                            const loaded = parsePersistedGroups(JSON.parse(result));
                            setGroups(loaded);
                            setCollapsedGroupIds(allButLastGroupIds(loaded));
                            setRenamingGroupId(null);
                        } catch (e) {
                            console.error('Failed to load highlights:', e);
                        }
                    }}
                    sx={{ width: 36, height: 36, border: '1px solid #444' }}
                >
                    <FolderOpenIcon fontSize="medium" />
                </IconButton>
                <IconButton
                    size="medium"
                    title="Save highlight rules to file"
                    onClick={async () => {
                        const filePath = await saveDialog({ filters: [{ name: 'Highlights', extensions: ['json'] }] }).catch(() => undefined);
                        if (filePath && groups) await writeTextFile(filePath, JSON.stringify(toPersistedFile(groups), null, 2));
                    }}
                    sx={{ width: 36, height: 36, border: '1px solid #444' }}
                >
                    <SaveIcon fontSize="medium" />
                </IconButton>
            </Box>
            <Box sx={{ overflow: 'auto', width: '100%', flex: 1, minHeight: 0 }}>
                {/* Checkboxes with a smaller padding than the small size (9px) so they fit in the narrow option columns */}
                <Table
                    size="small"
                    sx={{ tableLayout: 'fixed', overflow: 'visible', width: '100%', minWidth: TABLE_MIN_WIDTH, '& .MuiCheckbox-root': { p: 0.75 } }}
                >
                    {/* Sticky so the column labels stay visible when scrolling through many rules. Set on the head rather than on
                        its cells, so the rotated labels overflowing their cell are not covered by the next cell background */}
                    <TableHead sx={{ overflow: 'visible', position: 'sticky', top: 0, zIndex: 2, bgcolor: 'background.default' }}>
                        <TableRow sx={{ overflow: 'visible' }}>
                            <TableCell sx={{ width: RULE_INDENT_WIDTH, minWidth: RULE_INDENT_WIDTH, maxWidth: RULE_INDENT_WIDTH, p: 0, borderBottom: 'none' }} />
                            <TableCell
                                sx={{
                                    width: DRAG_COLUMN_WIDTH,
                                    minWidth: DRAG_COLUMN_WIDTH,
                                    maxWidth: DRAG_COLUMN_WIDTH,
                                    p: 0,
                                    borderBottom: 'none',
                                }}
                            />
                            {/* Horizontal padding of the body cell plus the one of the input, so the label lines up with the typed text.
                                Same bottom offset and line height as the rotated option labels, so all the labels sit on the same line */}
                            <TableCell sx={{ verticalAlign: 'bottom', minWidth: SENTENCE_MIN_COLUMN_WIDTH, pl: 0.5, pr: 1, pb: '4px', lineHeight: 1 }}>
                                Search
                            </TableCell>
                            {OPTION_COLUMNS.map((optionColumn) => {
                                return (
                                    <TableCell
                                        key={optionColumn.label}
                                        sx={{
                                            width: optionColumn.width,
                                            minWidth: optionColumn.width,
                                            maxWidth: optionColumn.width,
                                            p: 0,
                                            height: '72px',
                                            overflow: 'visible',
                                            verticalAlign: 'bottom',
                                        }}
                                    >
                                        <Box sx={{ position: 'relative', width: '100%', height: '100%', overflow: 'visible' }}>
                                            <Box sx={{
                                                position: 'absolute',
                                                bottom: 2,
                                                left: `${OPTION_LABEL_RIGHT_OFFSET_PX}px`,
                                                transformOrigin: 'left bottom',
                                                transform: 'rotate(-45deg)',
                                                whiteSpace: 'nowrap',
                                                lineHeight: 1,
                                            }}>
                                                {optionColumn.label}
                                            </Box>
                                        </Box>
                                    </TableCell>
                                );
                            })}
                            <TableCell
                                sx={{
                                    width: ACTION_COLUMN_WIDTH,
                                    minWidth: ACTION_COLUMN_WIDTH,
                                    maxWidth: ACTION_COLUMN_WIDTH,
                                    p: 0,
                                }}
                            />
                        </TableRow>
                    </TableHead>
                    <TableBody>
                        {groups?.map(renderGroup)}
                        <TableRow sx={{ '& td, & th': { borderBottom: 0 } }}>
                            <TableCell colSpan={11} align="center" sx={{ p: 0 }}>
                                <Box sx={{ display: 'flex', justifyContent: 'center', alignItems: 'center', minHeight: 40 }}>
                                    <Button size="small" startIcon={<AddIcon />} onClick={handleAddGroup} sx={{ textTransform: 'none' }}>
                                        Add group
                                    </Button>
                                </Box>
                            </TableCell>
                        </TableRow>
                    </TableBody>
                </Table>
            </Box>
        </Box>
    );
};

export default HighLighSettings;

