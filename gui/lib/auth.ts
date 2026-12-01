import NextAuth from 'next-auth';
import GitHub from 'next-auth/providers/github';

export const { handlers, signIn, signOut, auth } = NextAuth({
  providers: [GitHub],
  pages: {
    // Without `pages.signIn` next-auth redirects to its built-in sign-in page,
    // which this app does not serve.
    signIn: '/login'
  },
  callbacks: {
    // `middleware.ts` exports `auth` directly, which runs this callback. With
    // no callback defined next-auth treats every request as authorized, so all
    // pages were served to anonymous users; returning false makes `handleAuth`
    // redirect to `pages.signIn`.
    authorized: ({ auth }) => !!auth
  }
});
