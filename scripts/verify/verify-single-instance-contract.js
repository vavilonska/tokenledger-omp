import fs from 'node:fs';

const root = new URL('../../', import.meta.url);
const manifest = fs.readFileSync(new URL('src-tauri/Cargo.toml', root), 'utf8');
const application = fs.readFileSync(new URL('src-tauri/src/lib.rs', root), 'utf8');

if (!/^tauri-plugin-single-instance\s*=/m.test(manifest)) {
  throw new Error('The desktop manifest must include the Tauri single-instance plugin.');
}

const builderStart = application.indexOf('tauri::Builder::default()');
const singleInstance = application.indexOf(
  '.plugin(tauri_plugin_single_instance::init',
  builderStart,
);
if (builderStart < 0 || singleInstance < 0) {
  throw new Error('The Tauri builder must register the single-instance plugin.');
}

const firstPlugin = application.indexOf('.plugin(', builderStart);
if (firstPlugin !== singleInstance) {
  throw new Error('The single-instance plugin must remain the first registered Tauri plugin.');
}
if (!application.includes('window::activate_existing_instance(app);')) {
  throw new Error('A second launch must activate the existing application window.');
}

const beforeBuilder = application.slice(application.indexOf('pub fn run()'), builderStart);
if (!/if !windows_desktop::can_start\(\)\s*\{[^}]*return;/.test(beforeBuilder)) {
  throw new Error('Check the Windows desktop before acquiring the instance lock or WebView2.');
}
const setup = application.slice(
  application.indexOf('.setup(|app|'),
  application.indexOf('.invoke_handler('),
);
if (
  !/windows_desktop::launched_from_shortcut\(\)\s*\{\s*window::activate_existing_instance\(app\.handle\(\)\)/.test(
    setup,
  )
) {
  throw new Error('A cold Windows shortcut launch must show the dashboard.');
}

console.log('Desktop guard, single-instance registration and shortcut activation verified.');
