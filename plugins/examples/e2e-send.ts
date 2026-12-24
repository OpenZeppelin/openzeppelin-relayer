import { Speed } from "@openzeppelin/relayer-sdk";
import { PluginContext } from "../lib/plugin";

type SendParams = {
    relayer_id: string;
    to: string;
    value: number;
};

/**
 * Used by the integration tests: sends a transfer through the relayer, waits for
 * it, and returns what the plugin saw.
 */
export async function handler({ api, params }: PluginContext): Promise<Record<string, unknown>> {
    const { relayer_id, to, value } = params as SendParams;
    const relayer = api.useRelayer(relayer_id);

    const sent = await relayer.sendTransaction({
        to,
        value,
        data: "0x",
        gas_limit: 21000,
        speed: Speed.FAST,
    });
    const settled = await sent.wait({ interval: 500, timeout: 25_000 });

    return { id: sent.id, status: settled.status };
}
