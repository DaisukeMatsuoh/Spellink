import React, {useSyncExternalStore} from 'react';
import {getScreen, subscribe} from './src/session';
import {AskPanel} from './src/ui/AskPanel';
import {DiagnosticsScreen} from './src/ui/DiagnosticsScreen';
import {PairScreen} from './src/ui/PairScreen';
import {ReceiveScreen} from './src/ui/ReceiveScreen';
import {SettingsScreen} from './src/ui/SettingsScreen';
import {MuseNotesScreen} from './src/ui/MuseNotesScreen';

function App(): React.JSX.Element {
  const {screen, seq} = useSyncExternalStore(subscribe, getScreen);
  if (screen === 'ask') {
    return <AskPanel />;
  }
  if (screen === 'settings') {
    return <SettingsScreen key={seq} />;
  }
  if (screen === 'museNotes') {
    return <MuseNotesScreen key={seq} />;
  }
  if (screen === 'receive') {
    return <ReceiveScreen key={seq} />;
  }
  if (screen === 'pair') {
    return <PairScreen key={seq} />;
  }
  return <DiagnosticsScreen key={seq} />;
}

export default App;
