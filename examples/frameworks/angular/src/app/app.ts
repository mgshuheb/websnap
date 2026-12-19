import { Component, PLATFORM_ID, inject, signal } from '@angular/core';
import { isPlatformServer } from '@angular/common';
import { RouterOutlet } from '@angular/router';

@Component({
  imports: [RouterOutlet],
  selector: 'app-root',
  styles: [],
  template: `
    <h1>Hello, {{ title() }}</h1>
    <p>Rendered {{ where }}</p>

    <router-outlet />
  `,
})
export class App {
  protected readonly title = signal('angular');
  protected readonly where = isPlatformServer(inject(PLATFORM_ID)) ? 'on the server' : 'in the browser';
}
