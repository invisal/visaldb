/**
 * The colors of the pseudo code in the guide: a code block with the language "pseudo". The names
 * are the usual ones of a grammar, so each theme already has a color for them.
 */
export const pseudoCode = {
  name: "pseudo",
  scopeName: "source.pseudo",
  repository: {},
  patterns: [
    { match: "\"[^\"]*\"|'[^']*'", name: "string.quoted.double.pseudo" },
    {
      match: "\\b(class|fn|for each|in|do|while|if|break|return|and|or|not)\\b",
      name: "keyword.control.pseudo",
    },
    { match: "\\b(true|false|none)\\b", name: "constant.language.pseudo" },
    { match: "\\b[0-9]+\\b", name: "constant.numeric.pseudo" },
    // The name after "class", and the call in Next().
    { match: "(?<=\\bclass )\\w+", name: "entity.name.type.pseudo" },
    { match: "\\b\\w+(?=\\()", name: "entity.name.function.pseudo" },
    { match: "[=+<>]+", name: "keyword.operator.pseudo" },
  ],
};
