import {Editor} from './editor';
import {Settings} from './settings';
import {super_} from './super';

export class SuperPlayground {
  // If flags is an array, it holds the super flags of a docs example, which
  // runs with them and shows them in its Result header and settings panel.
  static setup(node, onQueryOrInputChange, flags) {
    const playground = new SuperPlayground(node, flags);
    node.__super_playground__ = playground;
    playground.setup(onQueryOrInputChange);
  }

  static teardown(node) {
    const playground = node.__super_playground__;
    if (playground) {
      playground.teardown();
      delete node.__super_playground__;
    }
  }

  constructor(node, flags) {
    this.node = node;
    this.flags = flags;
  }

  setup(onQueryOrInputChange) {
    this.input = new Editor({
      node: this.node.querySelector('.input pre'),
      onChange: () => {
        onQueryOrInputChange?.call(null, this.query.value, this.input.value);
        this.run();
      }
    });
    this.query = new Editor({
      node: this.node.querySelector('.query pre'),
      onChange: () => {
        onQueryOrInputChange?.call(null, this.query.value, this.input.value);
        this.run();
      },
      language: 'sql'
    });
    this.result = new Editor({
      node: this.node.querySelector('.result pre')
    });
    if (Array.isArray(this.flags)) {
      this.settings = new Settings({
        panel: this.node.querySelector('.result .settings'),
        button: this.node.querySelector('.result .settings-button'),
        flagsLabel: this.node.querySelector('.result .flags'),
        exampleFlags: this.flags,
        hasInput: !this.node.classList.contains('no-input'),
        onChange: (flags) => {
          this.flags = flags;
          this.run();
        }
      });
      this.flags = this.settings.flags;
    }
    onQueryOrInputChange?.call(null, this.query.value, this.input.value);
    this.run();
  }

  teardown() {
    this.input.teardown();
    this.query.teardown();
    this.result.teardown();
  }

  // run shows the result of the latest run, not of an earlier one that
  // finishes after it.
  async run() {
    const id = (this.runID = (this.runID ?? 0) + 1);
    const result = await super_({
      query: this.query.value,
      input: this.input.value,
      flags: this.flags
    });
    if (id === this.runID) this.result.value = result;
  }
}
