import { PostgreSQL } from "@codemirror/lang-sql";
import { defaultHighlightStyle } from "@codemirror/language";
import { oneDarkHighlightStyle } from "@codemirror/theme-one-dark";
import { highlightCode } from "@lezer/highlight";
import { type ReactNode, useMemo } from "react";
import { StyleModule } from "style-mod";
import { useDark } from "../theme";

/**
 * SQL to read, in the colors of the editor but without one. It comes with CodeMirror, so load
 * it with `lazy`, and show the plain text until then.
 */
export default function SqlCode({ code }: { code: string }) {
  const dark = useDark();
  const style = dark ? oneDarkHighlightStyle : defaultHighlightStyle;
  const parts = useMemo(() => {
    // The classes of a style mean nothing until its rules are in the page.
    if (style.module) {
      StyleModule.mount(document, style.module);
    }
    const parts: ReactNode[] = [];
    highlightCode(
      code,
      PostgreSQL.language.parser.parse(code),
      style,
      (text, classes) => {
        parts.push(
          classes ? (
            <span key={parts.length} className={classes}>
              {text}
            </span>
          ) : (
            text
          ),
        );
      },
      () => parts.push("\n"),
    );
    return parts;
  }, [code, style]);
  return <>{parts}</>;
}
