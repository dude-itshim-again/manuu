import React from "react";
import ReactDOM from "react-dom/client";
import { getCurrentWindow } from "@tauri-apps/api/window";
import App from "./App";
import Dashboard from "./Dashboard";
import Snipper from "./Snipper";
import "./styles.css";

const windowLabel = getCurrentWindow().label;

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    {windowLabel === "dashboard" ? (
      <Dashboard />
    ) : windowLabel === "snipper" ? (
      <Snipper />
    ) : (
      <App />
    )}
  </React.StrictMode>,
);
