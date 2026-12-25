import type { CompletionContext } from "@codemirror/autocomplete";
import { indentWithTab } from "@codemirror/commands";
import { PostgreSQL, sql } from "@codemirror/lang-sql";
import { Compartment, EditorState, Prec } from "@codemirror/state";
import { oneDark } from "@codemirror/theme-one-dark";
import { EditorView, keymap, placeholder } from "@codemirror/view";
import { basicSetup } from "codemirror";
import { useEffect, useRef } from "react";

type Props = {
  value: string;
  onChange: (value: string) => void;
  /** With the selection if there is one, else all of it. */
  onRun: (sql: string) => void;
  /** Tables and their columns, for completion. */
  schema: Record<string, string[]>;
  dark: boolean;
};

/**
 * PostgreSQL, with the tables. Its own completion offers columns only after `table.`, so every
 * column is offered as well, with its table beside it.
 */
function language(schema: Record<string, string[]>) {
  const columns = Object.entries(schema).flatMap(([table, names]) =>
    names.map((name) => ({ label: name, type: "property", detail: table, boost: -1 })),
  );
  const complete = (context: CompletionContext) => {
    const word = context.matchBefore(/\w+/);
    if (!word || (word.from === word.to && !context.explicit)) {
      return null;
    }
    // After a dot, it is a column of that table, which the language completes.
    if (context.state.sliceDoc(word.from - 1, word.from) === ".") {
      return null;
    }
    return { from: word.from, options: columns, validFor: /^\w*$/ };
  };
  const support = sql({ dialect: PostgreSQL, schema, upperCaseKeywords: true });
  return [support, support.language.data.of({ autocomplete: complete })];
}

/** CodeMirror for PostgreSQL. Ctrl+Enter, or Cmd+Enter, runs. */
export function CodeEditor({ value, onChange, onRun, schema, dark }: Props) {
  const parent = useRef<HTMLDivElement>(null);
  const view = useRef<EditorView>(null);
  // The editor is made once, and calls what is current.
  const latest = useRef({ onChange, onRun });
  latest.current = { onChange, onRun };
  const languageCompartment = useRef(new Compartment());
  const theme = useRef(new Compartment());

  // biome-ignore lint/correctness/useExhaustiveDependencies: made once; the effects below follow the props.
  useEffect(() => {
    if (!parent.current) {
      return;
    }
    const run = (editor: EditorView) => {
      const { from, to } = editor.state.selection.main;
      const text = from === to ? editor.state.doc.toString() : editor.state.sliceDoc(from, to);
      latest.current.onRun(text);
      return true;
    };
    const editor = new EditorView({
      parent: parent.current,
      state: EditorState.create({
        doc: value,
        extensions: [
          Prec.highest(keymap.of([{ key: "Mod-Enter", run }])),
          basicSetup,
          keymap.of([indentWithTab]),
          languageCompartment.current.of(language(schema)),
          theme.current.of(dark ? oneDark : []),
          placeholder("SELECT * FROM ..."),
          EditorView.updateListener.of((update) => {
            if (update.docChanged) {
              latest.current.onChange(update.state.doc.toString());
            }
          }),
          // Over the colors of One Dark, so that the editor is part of the page.
          Prec.highest(
            EditorView.theme({
              "&": { height: "100%", fontSize: "13px", backgroundColor: "transparent" },
              "&.cm-focused": { outline: "none" },
              ".cm-scroller": { fontFamily: "var(--font-mono)" },
              ".cm-gutters": {
                backgroundColor: "transparent",
                borderRight: "none",
                color: "var(--text-muted)",
              },
            }),
          ),
        ],
      }),
    });
    view.current = editor;
    return () => editor.destroy();
  }, []);

  useEffect(() => {
    view.current?.dispatch({
      effects: languageCompartment.current.reconfigure(language(schema)),
    });
  }, [schema]);

  useEffect(() => {
    view.current?.dispatch({ effects: theme.current.reconfigure(dark ? oneDark : []) });
  }, [dark]);

  // Text from outside, such as another database: only when it differs, or typing would jump.
  useEffect(() => {
    const editor = view.current;
    if (editor && editor.state.doc.toString() !== value) {
      editor.dispatch({ changes: { from: 0, to: editor.state.doc.length, insert: value } });
    }
  }, [value]);

  return <div ref={parent} className="h-full overflow-hidden" />;
}
