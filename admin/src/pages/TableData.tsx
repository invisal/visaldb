import {
  Add16Regular,
  ChevronLeft16Regular,
  ChevronRight16Regular,
  Delete16Regular,
} from "@fluentui/react-icons";
import { keepPreviousData, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Button,
  ContextMenu,
  DataGrid,
  type DataGridColumn,
  DataGridSelectEditor,
  type DataGridSelection,
  Dialog,
  LayoutBody,
  LayoutFooter,
  selectedRows,
  toast,
} from "@visaldb/design";
import {
  type Dispatch,
  lazy,
  type ReactNode,
  type SetStateAction,
  Suspense,
  useMemo,
  useRef,
  useState,
} from "react";
import { useParams } from "react-router";
import { type Cell, messageOf, runQuery } from "../api";
import { useBranch } from "../branch";
import { type ColumnInfo, getRows, PAGE_SIZE, type TableDetails, type TableKind } from "../catalog";
import { Loading } from "../components/Loading";
import { Notice } from "../components/Notice";
import {
  countOf,
  isNumeric,
  NOTHING,
  parse,
  type Staged,
  same,
  scriptOf,
  statementsOf,
  type Value,
} from "../staging";

/** A row as the grid shows it: with what was typed, if something was. */
type GridRow = {
  key: string;
  cells: Value[];
  /** As it was read. `null` for a row that is new. */
  original: Cell[] | null;
};

type Meta = { index: number; info: ColumnInfo };

type Change = { row: GridRow; index: number; value: Cell };

const NO_SELECTION: DataGridSelection = { active: null, ranges: [] };

/** Typed values go beside the rows; a change back to what the row has is no change. */
function withChanges(staged: Staged, changes: Change[]): Staged {
  const edits = { ...staged.edits };
  let added = staged.added;
  for (const { row, index, value } of changes) {
    if (!row.original) {
      added = added.map((each) =>
        each.key === row.key
          ? { ...each, cells: each.cells.map((cell, at) => (at === index ? value : cell)) }
          : each,
      );
      continue;
    }
    const values = { ...edits[row.key]?.values };
    if (same(value, row.original[index])) {
      delete values[index];
    } else {
      values[index] = value;
    }
    if (Object.keys(values).length === 0) {
      delete edits[row.key];
    } else {
      edits[row.key] = { original: row.original, values };
    }
  }
  return { ...staged, edits, added };
}

// With CodeMirror, which is most of the code and comes only when it is needed.
const SqlCode = lazy(() => import("../components/SqlCode"));

/** Counts on from a time, so that a key is not used again after this file is loaded again. */
let newRows = Date.now();

/**
 * The rows of a table, a page at a time. With a primary key they can be changed, added and
 * deleted: that is kept here, shown in color, and saved only after the SQL was shown.
 */
export function TableData({
  table,
  kind,
  details,
  header,
  staged,
  setStaged,
}: {
  table: string;
  kind: TableKind;
  details: TableDetails;
  /** The header of the tab, with these actions in it. */
  header: (actions: ReactNode) => ReactNode;
  /** Kept by the tab, so that a look at the structure does not lose it. */
  staged: Staged;
  setStaged: Dispatch<SetStateAction<Staged>>;
}) {
  const { name = "" } = useParams();
  const branch = useBranch();
  const queryClient = useQueryClient();
  const [chosen, setChosen] = useState(0);
  const [selection, setSelection] = useState(NO_SELECTION);
  const [review, setReview] = useState(false);
  const body = useRef<HTMLDivElement>(null);

  const pages = Math.max(1, Math.ceil(details.rows / PAGE_SIZE));
  // Rows that were deleted since.
  const page = Math.min(pages - 1, chosen);
  const keys = useMemo(
    () => details.columns.flatMap((column, index) => (column.primaryKey ? [index] : [])),
    [details.columns],
  );
  const orderBy = keys.map((index) => (details.columns[index] as ColumnInfo).name);
  const rows = useQuery({
    queryKey: ["rows", name, branch, table, page],
    queryFn: () => getRows(name, table, branch, orderBy, page),
    placeholderData: keepPreviousData,
  });
  // A row is found again by its primary key, so without one nothing can be changed.
  const editable =
    kind !== "view" && keys.length > 0 && rows.data?.columns.length === details.columns.length;

  const columns = useMemo(
    () =>
      details.columns.map((info, index): DataGridColumn<GridRow, Meta> => {
        const numeric = isNumeric(info.type);
        return {
          id: info.name,
          header: (
            <>
              {info.name} <span className="font-normal text-text-muted">{info.type}</span>
            </>
          ),
          value: (row) => row.cells[index],
          numeric,
          width: numeric ? 140 : 180,
          meta: { index, info },
          parse: (text) => parse(info.type, text),
          editor:
            info.type === "boolean"
              ? ({ value, commit, cancel }) => (
                  <DataGridSelectEditor
                    options={info.notNull ? ["true", "false"] : ["true", "false", "null"]}
                    value={String(value)}
                    commit={(text) => commit(text === "null" ? null : text === "true")}
                    cancel={cancel}
                  />
                )
              : undefined,
        };
      }),
    [details.columns],
  );

  const gridRows = useMemo(() => {
    const saved = (rows.data?.rows ?? []).map((original, index): GridRow => {
      const key =
        keys.length > 0 ? JSON.stringify(keys.map((column) => original[column])) : `#${index}`;
      const values = staged.edits[key]?.values;
      const cells = values
        ? original.map((cell, column) => (column in values ? (values[column] as Cell) : cell))
        : original;
      return { key, cells, original };
    });
    // New rows have no place yet: the table decides it when they are saved.
    return [...saved, ...staged.added.map(({ key, cells }) => ({ key, cells, original: null }))];
  }, [rows.data, keys, staged]);

  const first = details.rows === 0 ? 0 : page * PAGE_SIZE + 1;
  const last = Math.min(details.rows, (page + 1) * PAGE_SIZE);
  const count = countOf(staged);
  const picked = selectedRows(selection).flatMap((index) => gridRows[index] ?? []);

  const goTo = (next: number) => {
    setChosen(next);
    // The row numbers it points at mean other rows there.
    setSelection(NO_SELECTION);
  };
  const addRow = () => {
    newRows += 1;
    const cells: Value[] = details.columns.map(() => undefined);
    setStaged({ ...staged, added: [...staged.added, { key: `new ${newRows}`, cells }] });
    // Keys go to the grid, so that the row can be typed in at once.
    body.current?.querySelector<HTMLElement>('[role="grid"]')?.focus();
    const row = gridRows.length;
    setSelection({
      active: { row, column: 0 },
      ranges: [{ startRow: row, endRow: row, startColumn: 0, endColumn: 0 }],
    });
  };
  /** A new row is just gone. A saved one is deleted when the changes are saved. */
  const remove = (list: GridRow[]) => {
    const gone = new Set(list.filter((row) => !row.original).map((row) => row.key));
    const removed = { ...staged.removed };
    for (const row of list) {
      if (row.original) {
        removed[row.key] = row.original;
      }
    }
    setStaged({ ...staged, removed, added: staged.added.filter((row) => !gone.has(row.key)) });
    setSelection(NO_SELECTION);
  };
  const keep = (row: GridRow) => {
    const { [row.key]: _, ...removed } = staged.removed;
    setStaged({ ...staged, removed });
  };
  const discard = () => {
    setStaged(NOTHING);
    setSelection(NO_SELECTION);
  };

  return (
    <>
      {header(
        editable && (
          <>
            {picked.length > 0 && (
              <Button size="sm" variant="ghost" onClick={() => remove(picked)}>
                <Delete16Regular />
                Delete {picked.length}
              </Button>
            )}
            {/* Last, so that it stays where it is when Delete shows. */}
            <Button size="sm" variant="ghost" onClick={addRow}>
              <Add16Regular />
              Add row
            </Button>
          </>
        ),
      )}
      <LayoutBody>
        {rows.isPending && <Loading className="p-4" />}
        {rows.isError && (
          <div className="p-4">
            <Notice>{rows.error.message}</Notice>
          </div>
        )}
        {rows.data && (
          <div ref={body} className="h-full">
            <DataGrid<GridRow, Meta>
              aria-label={table}
              rows={gridRows}
              columns={columns}
              getRowKey={(row) => row.key}
              rowNumbers
              rowNumberOffset={page * PAGE_SIZE}
              selection={selection}
              onSelectionChange={setSelection}
              readOnly={(row) => row.key in staged.removed}
              rowTone={(row) =>
                row.key in staged.removed ? "removed" : row.original ? undefined : "added"
              }
              cellTone={(row, column) =>
                row.original && (column.meta as Meta).index in (staged.edits[row.key]?.values ?? {})
                  ? "changed"
                  : undefined
              }
              renderCell={({ value }) =>
                value === undefined ? (
                  <span className="text-text-muted italic">default</span>
                ) : undefined
              }
              contextMenu={({ row, column, value, copy }) => (
                <>
                  <ContextMenu.Item onClick={copy}>Copy</ContextMenu.Item>
                  {editable && (
                    <>
                      {column && value !== null && !(row.key in staged.removed) && (
                        <ContextMenu.Item
                          onClick={() =>
                            setStaged(
                              withChanges(staged, [
                                { row, index: (column.meta as Meta).index, value: null },
                              ]),
                            )
                          }
                        >
                          Set to null
                        </ContextMenu.Item>
                      )}
                      <ContextMenu.Separator />
                      <ContextMenu.Item onClick={addRow}>Add row</ContextMenu.Item>
                      {row.key in staged.removed ? (
                        <ContextMenu.Item onClick={() => keep(row)}>Keep row</ContextMenu.Item>
                      ) : (
                        <ContextMenu.Item danger onClick={() => remove([row])}>
                          Delete row
                        </ContextMenu.Item>
                      )}
                    </>
                  )}
                </>
              )}
              onCellsChange={
                editable
                  ? (changes) =>
                      setStaged((staged) =>
                        withChanges(
                          staged,
                          changes.map(({ row, column, value }) => ({
                            row,
                            index: (column.meta as Meta).index,
                            value: value as Cell,
                          })),
                        ),
                      )
                  : undefined
              }
            />
          </div>
        )}
      </LayoutBody>
      <LayoutFooter>
        <Button
          size="icon-sm"
          variant="ghost"
          aria-label="Previous page"
          disabled={page === 0}
          onClick={() => goTo(page - 1)}
        >
          <ChevronLeft16Regular />
        </Button>
        <Button
          size="icon-sm"
          variant="ghost"
          aria-label="Next page"
          disabled={page + 1 >= pages}
          onClick={() => goTo(page + 1)}
        >
          <ChevronRight16Regular />
        </Button>
        <span className="truncate tabular-nums">
          {first.toLocaleString()}–{last.toLocaleString()} of {details.rows.toLocaleString()}
          {orderBy.length > 0 ? `, by ${orderBy.join(", ")}` : ""}
        </span>
        {rows.isPlaceholderData && <Loading />}
        {rows.data && !editable && (
          <span className="ml-auto truncate text-text-muted">
            {kind === "view"
              ? "Read only: a view"
              : kind === "timeseries"
                ? "Read only: a time series"
                : "Read only: without a primary key, a row cannot be found again"}
          </span>
        )}
        {count > 0 && (
          <div className="ml-auto flex shrink-0 items-center gap-2">
            <span className="tabular-nums">
              {count} {count === 1 ? "row" : "rows"} not saved
            </span>
            <Button size="sm" variant="ghost" onClick={discard}>
              Discard
            </Button>
            <Button size="sm" variant="primary" onClick={() => setReview(true)}>
              Review and save
            </Button>
          </div>
        )}
      </LayoutFooter>
      {review && (
        <Review
          table={table}
          statements={statementsOf(table, details.columns, staged)}
          onSaved={() => {
            discard();
            // Sizes and counts changed with the rows.
            for (const key of ["rows", "table", "tables", "size"]) {
              queryClient.invalidateQueries({ queryKey: [key, name] });
            }
          }}
          onClosed={() => setReview(false)}
        />
      )}
    </>
  );
}

/** Shows the SQL of the changes, and runs it only when that is asked for. */
function Review({
  table,
  statements,
  onSaved,
  onClosed,
}: {
  table: string;
  statements: string[];
  onSaved: () => void;
  onClosed: () => void;
}) {
  const { name = "" } = useParams();
  const branch = useBranch();
  const [open, setOpen] = useState(true);
  const script = scriptOf(statements);

  const save = async () => {
    let response: Awaited<ReturnType<typeof runQuery>>;
    try {
      response = await runQuery(name, script, branch);
    } catch (error) {
      return messageOf(error);
    }
    const { error, results } = response;
    if (error) {
      // After BEGIN, the statements count from 1.
      const which = statements.length > 1 ? ` In statement ${error.statement}.` : "";
      return `${error.code}: ${error.message}.${which} Nothing was saved.`;
    }
    // An UPDATE or DELETE that finds no row is no error, but the row was not as we read it.
    const own = statements.length > 1 ? results.slice(1, -1) : results;
    const missed = own.filter(
      (result, index) => result.changes === 0 && !statements[index]?.startsWith("INSERT"),
    ).length;
    const changed = own.reduce((sum, result) => sum + result.changes, 0);
    onSaved();
    if (missed > 0) {
      toast.error(
        `${missed} of ${statements.length} statements changed nothing in ${table}: those rows were changed or deleted since they were read.`,
      );
    } else {
      toast(`Saved ${changed} ${changed === 1 ? "row" : "rows"} of ${table}`);
    }
  };

  return (
    <Dialog.Root open={open} onOpenChange={setOpen} onClosed={onClosed} onAction={save}>
      <Dialog.Content className="max-w-2xl">
        <Dialog.Title>
          Save the changes to <span className="font-mono">{table}</span>?
        </Dialog.Title>
        <Dialog.Body>
          <Dialog.Description>
            {statements.length === 1
              ? "This statement runs"
              : `These ${statements.length} statements run in one transaction, so all of them are saved or none,`}{" "}
            on branch <span className="font-mono">{branch}</span>.
          </Dialog.Description>
          <pre className="max-h-80 overflow-auto rounded-md border border-line bg-sidebar p-3 font-mono text-[13px] leading-5 whitespace-pre-wrap">
            <Suspense fallback={script}>
              <SqlCode code={script} />
            </Suspense>
          </pre>
        </Dialog.Body>
        <Dialog.Footer>
          <Dialog.Close>Keep editing</Dialog.Close>
          <Dialog.Submit variant="primary">Run and save</Dialog.Submit>
        </Dialog.Footer>
      </Dialog.Content>
    </Dialog.Root>
  );
}
