const ts = require('typescript');

// ts-jest leaves a `.mjs` file as an ES module whatever `module` says, and Jest runs CommonJS.
module.exports = {
  process(source) {
    const { outputText } = ts.transpileModule(source, {
      compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
    });
    return { code: outputText };
  },
};
