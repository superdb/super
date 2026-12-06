// The super flags a playground example runs with, and the settings panel
// that shows them and lets the reader change them.
//
// FLAG_KINDS mirrors the kinds in mdtest/spqflags, which mdtest uses to run
// each example and the Wasm runner uses to check the flags it's given.

const FLAG_KINDS = [
  {
    name: 'Type checking',
    def: '-static',
    flags: [
      ['-static', 'statically type check the input'],
      ['-dynamic', 'dynamically type check the input'],
    ],
  },
  {
    name: 'Output format',
    def: '-s',
    flags: [
      ['-s', 'line-oriented SUP'],
      ['-S', 'formatted SUP'],
      ['-j', 'line-oriented JSON'],
      ['-J', 'formatted JSON'],
      ['-f=csv', 'CSV'],
      ['-f=line', 'one line per value'],
      ['-f=tsv', 'TSV'],
    ],
  },
  {
    name: 'Super values',
    def: '',
    flags: [['-superfused', 'display super values instead of defusing them']],
  },
];

// normalize returns the flags in the order of their kinds.
export function normalize(flags) {
  const out = [];
  for (const kind of FLAG_KINDS) {
    const f = flags.find((f) => kind.flags.some(([k]) => k === f));
    if (f) out.push(f);
  }
  // Keep any flag this file doesn't know so the Wasm runner reports it.
  return out.concat(flags.filter((f) => !out.includes(f)));
}

// args returns flags plus the defaults they don't override, as the Wasm
// runner and mdtest run them.
function args(flags) {
  const out = [];
  for (const kind of FLAG_KINDS) {
    const f = flags.find((f) => kind.flags.some(([k]) => k === f)) ?? kind.def;
    if (f) out.push(f);
  }
  return out;
}

let nextID = 0;

// Settings is the settings panel of one example.  onChange is called with
// the new flags whenever the reader changes them.
export class Settings {
  constructor({panel, button, flagsLabel, exampleFlags, hasInput, onChange}) {
    this.panel = panel;
    this.button = button;
    this.flagsLabel = flagsLabel;
    this.exampleFlags = normalize(exampleFlags);
    this.hasInput = hasInput;
    this.onChange = onChange;
    this.id = nextID++;
    this.panel.id = `super-example-settings-${this.id}`;
    this.button.setAttribute('aria-controls', this.panel.id);
    this.button.addEventListener('click', () => this.toggle());
    this.flagsLabel.addEventListener('click', () => this.toggle());
    this.build();
    this.set(this.exampleFlags);
  }

  toggle() {
    const open = this.panel.hidden;
    this.panel.hidden = !open;
    this.button.setAttribute('aria-expanded', open);
  }

  build() {
    const command = document.createElement('code');
    command.className = 'command';
    command.title =
      'The super command that runs this example, with its query as <query> and its input on standard input';
    this.command = command;
    this.panel.append(command);

    this.inputs = [];
    for (const [k, kind] of FLAG_KINDS.entries()) {
      const fieldset = document.createElement('fieldset');
      const legend = document.createElement('legend');
      legend.textContent = kind.name;
      const options = document.createElement('div');
      options.className = 'options';
      fieldset.append(legend, options);
      for (const [flag, description] of kind.flags) {
        const label = document.createElement('label');
        label.title = description;
        const input = document.createElement('input');
        input.type = kind.def ? 'radio' : 'checkbox';
        input.name = `super-example-${this.id}-${k}`;
        input.value = flag;
        input.addEventListener('change', () => this.changed());
        const code = document.createElement('code');
        code.textContent = flag;
        label.append(input, code);
        options.append(label);
        this.inputs.push(input);
      }
      this.panel.append(fieldset);
    }

    const reset = document.createElement('button');
    reset.type = 'button';
    reset.className = 'reset';
    reset.textContent = 'Reset';
    reset.title = "Run with this example's own flags";
    reset.addEventListener('click', () => {
      this.set(this.exampleFlags);
      this.onChange(this.flags);
    });
    this.reset = reset;
    this.panel.append(reset);
  }

  // set updates the panel and label to show flags.
  set(flags) {
    this.flags = normalize(flags);
    const effective = args(this.flags);
    for (const input of this.inputs) {
      input.checked = effective.includes(input.value);
    }
    this.command.textContent =
      `super ${effective.join(' ')} -c <query>` + (this.hasInput ? ' -' : '');
    this.flagsLabel.textContent = this.flags.join(' ');
    this.flagsLabel.hidden = this.flags.length === 0;
    const modified = this.flags.join(' ') !== this.exampleFlags.join(' ');
    this.reset.hidden = !modified;
    this.panel.closest('.super-example')?.classList.toggle('modified', modified);
  }

  changed() {
    const flags = this.inputs
      .filter((i) => i.checked)
      .map((i) => i.value)
      .filter((f) => !FLAG_KINDS.some((k) => k.def === f));
    this.set(flags);
    this.onChange(this.flags);
  }
}
