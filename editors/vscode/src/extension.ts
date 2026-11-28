import * as vscode from "vscode";
import {
  LanguageClient,
  LanguageClientOptions,
  ServerOptions,
} from "vscode-languageclient/node";

let client: LanguageClient | undefined;

async function startClient(context: vscode.ExtensionContext): Promise<void> {
  const config = vscode.workspace.getConfiguration("noev");
  const serverPath = config.get<string>("serverPath", "noev");

  const serverOptions: ServerOptions = {
    command: serverPath,
    args: ["lsp"],
  };

  const clientOptions: LanguageClientOptions = {
    documentSelector: [{ scheme: "file", language: "noev" }],
    synchronize: {
      fileEvents: vscode.workspace.createFileSystemWatcher("**/*.nv"),
    },
  };

  client = new LanguageClient(
    "noev",
    "Noev Language Server",
    serverOptions,
    clientOptions
  );
  await client.start();
  context.subscriptions.push({
    dispose: () => {
      void client?.stop();
    },
  });
}

export async function activate(context: vscode.ExtensionContext): Promise<void> {
  await startClient(context);

  context.subscriptions.push(
    vscode.commands.registerCommand("noev.restartServer", async () => {
      if (client) {
        await client.stop();
        client = undefined;
      }
      await startClient(context);
      vscode.window.showInformationMessage("Noev language server restarted.");
    })
  );

  context.subscriptions.push(
    vscode.workspace.onDidChangeConfiguration(async (event) => {
      if (event.affectsConfiguration("noev.serverPath")) {
        if (client) {
          await client.stop();
          client = undefined;
        }
        await startClient(context);
      }
    })
  );
}

export async function deactivate(): Promise<void> {
  if (client) {
    await client.stop();
    client = undefined;
  }
}
