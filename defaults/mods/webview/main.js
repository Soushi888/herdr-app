import { View, div } from "gpui-kit";
import { theme } from "herdr";

// A placeholder, not the page: the app draws the webview itself over this pane (src/window/webview_pane.rs).
// It shows only while a pane's page has not been drawn yet.
export default class Webview extends View {
  render() {
    return div().p(12).text_color(theme().dim).child("Loading the page...");
  }
}
