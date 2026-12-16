import App from "./App.svelte";
import { mount } from "svelte";
import "./tokens.css";
import "./fonts.css";

const app = mount(App, { target: document.getElementById("app")! });

export default app;
