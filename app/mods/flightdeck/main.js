import { View, div } from "gpui-kit";
import { props, nextCommand, checking } from "herdr";
import BarView from "./bar.js";
import BellPopover from "./bell.js";
import SwarmView from "./swarm.js";
import RoutinesView from "./routines.js";
import BoardView from "./board.js";

const VIEWS = {
  bar: BarView,
  bell: BellPopover,
  swarm: SwarmView,
  routines: RoutinesView,
  board: BoardView,
};

export default class FlightdeckMod extends View {
  init(p, cx) {
    const given = p ?? props() ?? {};
    const app = given.app ?? props()?.app ?? "swarm";
    const Impl = VIEWS[app] ?? SwarmView;
    this.view = new Impl();
    this.view.init?.(given, cx);

    if (!checking() && typeof this.view.command === "function") {
      this.alive = true;
      cx.spawn(async (cx) => {
        while (this.alive) {
          const cmd = await nextCommand();
          if (!this.alive) break;
          this.view.command?.(cmd, cx);
          cx.notify();
        }
      });
    }
  }

  close() {
    this.alive = false;
    this.view?.close?.();
  }

  render(cx) {
    return this.view ? this.view.render(cx) : div();
  }
}
