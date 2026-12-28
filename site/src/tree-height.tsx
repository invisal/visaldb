import { Card, Field, Slider } from "@visaldb/design";
import { useState } from "react";

/* For the guide: how high a B-tree is for a number of items. An item is one key with its value. Move the sliders to see. */

/** What the first slider steps through: 1, 2 and 5 of each power of ten, from a thousand to a trillion. */
const itemCounts = Array.from(
  { length: 28 },
  (_, i) => [1, 2, 5][i % 3] * 10 ** (3 + Math.floor(i / 3)),
);

const words = new Intl.NumberFormat("en", { notation: "compact", compactDisplay: "long" });

/** The leaves are the first level. Each level above has one node for as many nodes as an internal node holds. */
function levels(items: number, inLeaf: number, inInternal: number) {
  let nodes = Math.ceil(items / inLeaf);
  let height = 1;
  while (nodes > 1) {
    nodes = Math.ceil(nodes / inInternal);
    height++;
  }
  return height;
}

export function TreeHeight() {
  const [step, setStep] = useState(itemCounts.indexOf(1_000_000));
  // Near what a node of visaldb holds, for items of 100 bytes with a number as the key.
  const [inLeaf, setInLeaf] = useState(35);
  const [inInternal, setInInternal] = useState(110);
  const height = levels(itemCounts[step], inLeaf, inInternal);

  return (
    <Card className="mx-auto w-full max-w-lg divide-y divide-line">
      <div className="flex flex-col gap-4 px-5 py-4">
        <Field.Root>
          <Field.Label className="font-normal">Number of items</Field.Label>
          <Slider
            min={0}
            max={itemCounts.length - 1}
            largeStep={3}
            value={step}
            onValueChange={setStep}
            formatValue={(step) => words.format(itemCounts[step])}
          />
        </Field.Root>
        <Field.Root>
          <Field.Label className="font-normal">
            Keys that fit inside an <strong className="font-semibold">internal node</strong>
          </Field.Label>
          <Slider min={10} max={500} step={10} value={inInternal} onValueChange={setInInternal} />
        </Field.Root>
        <Field.Root>
          <Field.Label className="font-normal">
            Items that fit inside a <strong className="font-semibold">leaf node</strong>
          </Field.Label>
          <Slider min={5} max={400} step={5} value={inLeaf} onValueChange={setInLeaf} />
        </Field.Root>
      </div>
      <div className="flex items-baseline gap-3 bg-sidebar px-5 py-4">
        <span className="font-medium">Tree height</span>
        <span className="ml-auto text-text-muted">A look up reads {height} nodes</span>
        <output className="text-2xl font-semibold tabular-nums">{height}</output>
      </div>
    </Card>
  );
}
