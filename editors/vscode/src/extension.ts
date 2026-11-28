import * as vscode from "vscode";
import {
  LanguageClient,
  LanguageClientOptions,
  ServerOptions,
} from "vscode-languageclient/node";

let client: LanguageClient | undefined;
let watcher: vscode.FileSystemWatcher | undefined;

async function stopClient(): Promise<void> {
  if (client) {
    const active = client;
    client = undefined;
    await active.stop();
  }
  if (watcher) {
    watcher.dispose();
    watcher = undefined;
  }
}

async function startClient(): Promise<void> {
  await stopClient();
  const config = vscode.workspace.getConfiguration("noev");
  const serverPath = config.get<string>("serverPath", "noev");

  const serverOptions: ServerOptions = {
    command: serverPath,
    args: ["lsp"],
  };

  watcher = vscode.workspace.createFileSystemWatcher("**/*.nv");
  const clientOptions: LanguageClientOptions = {
    documentSelector: [{ scheme: "file", language: "noev" }],
    synchronize: {
      fileEvents: watcher,
    },
  };

  const next = new LanguageClient(
    "noev",
    "Noev Language Server",
    serverOptions,
    clientOptions
  );
  client = next;
  await next.start();
}

export async function activate(context: vscode.ExtensionContext): Promise<void> {
  context.subscriptions.push(
    {
      dispose: () => {
        void stopClient();
      },
    },
    vscode.commands.registerCommand("noev.restartServer", async () => {
      await startClient();
      vscode.window.showInformationMessage("Noev language server restarted.");
    }),
    vscode.workspace.onDidChangeConfiguration(async (event) => {
      if (event.affectsConfiguration("noev.serverPath")) {
        await startClient();
      }
    })
  );

  await startClient();
}

export async function deactivate(): Promise<void> {
  await stopClient();
}
